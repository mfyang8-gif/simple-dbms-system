// src/storage/buffer_pool.rs
//
// 【模块职责】
// 在内存中缓存磁盘页，减少物理 IO 次数。
//
// 【并发设计】
// 每个 Page 用 Arc<RwLock<Page>> 包装，实现页级读写锁。
// BufferPool 自身所有方法均为 &self，可被多线程共享（需 Arc<BufferPool>）。
//
// 【WAL 集成】
// BufferPool 是内存页落盘的唯一咽喉（flush / evict 两条路径）。
// 因此"日志先行"铁律在此强制：脏页写盘前，必须先 flush_to(pageLSN)。
//
// 【淘汰策略 — LRU（哈希表 + 双向链表）】
//
// 结构就是教科书那套：
//   map   : 页号 → 槽号        （O(1) 判断"在不在池里"）
//   链表  : 槽号之间用 prev/next 串起来，head = 最近访问，tail = 最久访问
//
// 命中：把该槽从链表里摘下、挂到 head（O(1)，只改 4 个指针）
// 淘汰：直接取 tail（O(1)），tail 被钉住才往前挪
//
// 为什么不用 std::collections::LinkedList：它只提供两端 push/pop，
// 没有"把中间某个节点移到头部"的能力，而 LRU 每次命中都要做这件事。
// 所以这里用「Vec<Option<Slot>> + usize 索引」自己串链表（arena 式）：
// 不用 unsafe、不用 Rc/RefCell、不多加第三方依赖，同时保留 O(1)。
//
// 为什么不用 Clock：本引擎服务端是 `Arc<Mutex<DbRegistry>>` 全局串行，
// 同一时刻只有一条 SQL 在跑，缓冲池不存在并发访问。Clock 的"二次机会"
// 依赖"扫描期间有人把引用位重新置 1"，单线程下这个前提不成立，实际行为
// 退化成 FIFO（扫描一圈清位全是白扫）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::config::BUFFER_POOL_SIZE;
use crate::recovery::log_manager::LogManager;
use crate::storage::disk_manager::DiskManager;
use crate::storage::page::Page;
use crate::storage::page_header::PageHeader;

/// 被 Arc<RwLock> 包装的页引用类型
pub type SharedPage = Arc<RwLock<Page>>;

/// 链表节点：一个节点 = 缓冲池里的一个槽位
struct Slot {
    page_id: u32,
    page: SharedPage,
    /// 前一个节点（更久没访问的方向，朝 tail 走）
    prev: Option<usize>,
    /// 后一个节点（更近访问的方向，朝 head 走）
    next: Option<usize>,
}

/// LRU 索引：哈希表定位 + 双向链表排序
///
/// 所有字段放在同一个 Mutex 里，是为了让「摘链 → 改表 → 挂头」这一串
/// 指针操作原子完成。拆成多个锁就会留下"链表说它在，map 说它不在"的中间态。
struct LruIndex {
    /// 页号 → 槽号
    map: HashMap<u32, usize>,
    /// 槽位池：下标就是槽号，None 表示该槽目前空着（可被复用）
    slots: Vec<Option<Slot>>,
    /// 空闲槽号，装入时优先复用，避免 slots 无限增长
    free: Vec<usize>,
    /// 链表头：最近刚被访问过的槽
    head: Option<usize>,
    /// 链表尾：最久没被访问过的槽——淘汰就从这里拿
    tail: Option<usize>,
}

impl LruIndex {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            slots: Vec::with_capacity(BUFFER_POOL_SIZE),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn slot(&self, idx: usize) -> &Slot {
        self.slots[idx]
            .as_ref()
            .expect("LRU 索引不一致：map 指向了一个空槽")
    }

    /// 只把节点从链表里摘下来，槽位和 map 都不动
    fn unlink(&mut self, idx: usize) {
        let (prev, next) = {
            let s = self.slot(idx);
            (s.prev, s.next)
        };
        match prev {
            Some(p) => self.slots[p].as_mut().unwrap().next = next,
            None => self.head = next, // 它本来就是 head
        }
        match next {
            Some(n) => self.slots[n].as_mut().unwrap().prev = prev,
            None => self.tail = prev, // 它本来就是 tail
        }
    }

    /// 把已在池中的节点挂到链表头（节点必须已从链上摘下）
    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let s = self.slots[idx].as_mut().unwrap();
            s.prev = None;
            s.next = old_head;
        }
        match old_head {
            Some(h) => self.slots[h].as_mut().unwrap().prev = Some(idx),
            None => self.tail = Some(idx), // 原来是空链，新节点同时也是 tail
        }
        self.head = Some(idx);
    }

    /// 命中时调用：把该槽挪到链表头，表示"刚刚用过"
    fn touch(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return; // 已经在最前面，省掉 4 次指针改动
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    /// 装入一个新页：占一个空槽（优先复用 free），挂到链表头
    fn insert_front(&mut self, page_id: u32, page: SharedPage) -> usize {
        let idx = match self.free.pop() {
            Some(i) => i,
            None => {
                self.slots.push(None);
                self.slots.len() - 1
            }
        };
        self.slots[idx] = Some(Slot {
            page_id,
            page,
            prev: None,
            next: None,
        });
        self.map.insert(page_id, idx);
        self.push_front(idx);
        idx
    }

    /// 把节点彻底请出池子：摘链 + 清 map + 回收槽号，返回它的页引用
    fn remove(&mut self, idx: usize) -> SharedPage {
        self.unlink(idx);
        let slot = self.slots[idx]
            .take()
            .expect("LRU 索引不一致：要删的槽是空的");
        self.map.remove(&slot.page_id);
        self.free.push(idx);
        slot.page
    }

    ///从链表尾往前找第一个"没被外部持有"的槽，摘下并返回（页号, 页）
    fn pop_lru_victim(&mut self) -> std::io::Result<(u32, SharedPage)> {
        let mut cur = self.tail;
        while let Some(idx) = cur {
            let (prev, page_id, unpinned) = {
                let s = self.slot(idx);
                // 基线=1：Arc 只存在槽里一份；大于 1 说明调用方正拿着这页
                (s.prev, s.page_id, Arc::strong_count(&s.page) == 1)
            };
            if unpinned {
                let page = self.remove(idx);
                return Ok((page_id, page));
            }
            cur = prev; // 正在被用，往更新的一头挪一格继续找
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "LRU eviction failed: all pages are pinned",
        ))
    }

    /// 按链表从头到尾列出页号（测试用，也是这个结构最大的好处：顺序可读）
    #[cfg(test)]
    fn order(&self) -> Vec<u32> {
        let mut out = Vec::new();
        let mut cur = self.head;
        while let Some(idx) = cur {
            let s = self.slot(idx);
            out.push(s.page_id);
            cur = s.next;
        }
        out
    }
}

/// 缓冲池：管理内存中的页缓存（线程安全，固定大小，LRU 淘汰）
pub struct BufferPool {
    /// 页号 ↔ 槽号的索引，以及 LRU 链表。所有指针改动都在这把锁里完成。
    lru: Mutex<LruIndex>,
    disk_manager: Mutex<DiskManager>,
    /// WAL 日志管理器：脏页落盘前强制"日志先行"
    log_manager: Arc<LogManager>,
    /// 串行化「淘汰 → 读盘 → 装入」。这一整段中间池子少一页，
    /// 让第二个装入者同时跑就会重复淘汰、重复读同一个页。
    load_lock: Mutex<()>,
}

impl BufferPool {
    pub fn new(disk_manager: DiskManager, log_manager: Arc<LogManager>) -> Self {
        Self {
            lru: Mutex::new(LruIndex::new()),
            disk_manager: Mutex::new(disk_manager),
            log_manager,
            load_lock: Mutex::new(()),
        }
    }

    /// 暴露日志管理器，供上层（Table/page_ops）构造 WalContext 写日志
    pub fn log_manager(&self) -> &Arc<LogManager> {
        &self.log_manager
    }

    /// 获取指定页的共享引用（线程安全）
    ///
    /// 命中：把该页挪到链表头，返回 Arc clone（O(1)）
    /// 未命中：淘汰 tail → 读盘 → 挂到链表头
    pub fn fetch_page(&self, page_id: u32) -> std::io::Result<SharedPage> {
        {
            let mut lru = self.lru.lock().unwrap();
            if let Some(&idx) = lru.map.get(&page_id) {
                let page = Arc::clone(&lru.slot(idx).page);
                lru.touch(idx);
                return Ok(page);
            }
        }

        self.load_page_from_disk(page_id)?;

        let lru = self.lru.lock().unwrap();
        let idx = *lru.map.get(&page_id).expect("刚装入的页却不在索引里");
        Ok(Arc::clone(&lru.slot(idx).page))
    }

    /// 将所有脏页刷回磁盘（落盘前强制日志先行）
    pub fn flush(&self) -> std::io::Result<()> {
        let lru = self.lru.lock().unwrap();
        let mut dm = self.disk_manager.lock().unwrap();
        for slot in lru.slots.iter().flatten() {
            let mut page = slot.page.write().unwrap();
            if page.is_dirty {
                self.wal_flush_before_write(&page)?;
                dm.write_page(page.id, &page.data)?;
                page.is_dirty = false;
            }
        }
        Ok(())
    }

    /// 从磁盘加载指定页到缓存
    ///
    /// 三段，IO 全部放在 lru 锁之外：
    ///   ① 淘汰：持锁从链表尾摘一个牺牲页，随即放锁
    ///   ② 落盘旧页 + 读入新页：不持 lru 锁，只持 load_lock
    ///   ③ 装入：持锁挂到链表头
    fn load_page_from_disk(&self, page_id: u32) -> std::io::Result<()> {
        let _loading = self.load_lock.lock().unwrap();

        {
            let lru = self.lru.lock().unwrap();
            if lru.map.contains_key(&page_id) {
                return Ok(()); // 排队等 load_lock 期间别人已经装进来了
            }
        }

        // ① 池满则先摘一个牺牲页出来（摘完它就不在池里了）
        let victim = {
            let mut lru = self.lru.lock().unwrap();
            if lru.map.len() >= BUFFER_POOL_SIZE {
                Some(lru.pop_lru_victim()?)
            } else {
                None
            }
        };

        // ② 牺牲页若是脏的，先保日志、再写盘
        if let Some((_, old)) = victim {
            let mut page = old.write().unwrap();
            if page.is_dirty {
                self.wal_flush_before_write(&page)?;
                let mut dm = self.disk_manager.lock().unwrap();
                dm.write_page(page.id, &page.data)?;
                page.is_dirty = false;
            }
        }

        let mut page = Page::new(page_id);
        {
            let mut dm = self.disk_manager.lock().unwrap();
            dm.read_page(page_id, &mut page.data)?;
        }

        // ③ 挂到链表头
        let mut lru = self.lru.lock().unwrap();
        if lru.map.contains_key(&page_id) {
            return Ok(()); // 理论到不了这里：load_lock 已串行化
        }
        lru.insert_front(page_id, Arc::new(RwLock::new(page)));
        Ok(())
    }

    /// WAL 检查：若该页 pageLSN 是日志分配过的（<= curr_lsn），
    /// 则强制把日志 fsync 到 pageLSN，满足"日志先行"。
    /// 对未记日志的页（pageLSN=0）或非 Slotted 页（Page0/Page1 的 [8..16) 垃圾值 > curr_lsn）安全跳过。
    fn wal_flush_before_write(&self, page: &Page) -> std::io::Result<()> {
        let page_lsn = PageHeader::read_page_lsn(page);
        if page_lsn <= self.log_manager.curr_lsn() {
            self.log_manager.flush_to(page_lsn)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::log_manager::LogManager;

    /// 每个测试独占一组文件：测试默认并行跑，共用一个文件名会互相删
    fn setup(tag: &str) -> BufferPool {
        let db_path = format!("./data/test_bp_{}.db", tag);
        let log_path = format!("./data/test_bp_{}.log", tag);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&log_path);
        std::fs::create_dir_all("./data").unwrap();

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&db_path)
            .unwrap();

        let dm = DiskManager::from_file(file);
        let lm = Arc::new(LogManager::from_path(&log_path).unwrap());
        BufferPool::new(dm, lm)
    }

    /// 填满缓冲池：页号 0..64 依次装入。
    /// 链表顺序（head→tail）就是 63,62,...,1,0，页 0 在尾部最古老。
    fn fill(bp: &BufferPool) {
        for pid in 0..BUFFER_POOL_SIZE as u32 {
            drop(bp.fetch_page(pid).unwrap());
        }
        assert_eq!(bp.lru.lock().unwrap().map.len(), BUFFER_POOL_SIZE);
    }

    fn has_page(bp: &BufferPool, pid: u32) -> bool {
        bp.lru.lock().unwrap().map.contains_key(&pid)
    }

    fn pool_len(bp: &BufferPool) -> usize {
        bp.lru.lock().unwrap().map.len()
    }

    /// 链表顺序（head → tail）：越靠前越近被访问
    fn order(bp: &BufferPool) -> Vec<u32> {
        bp.lru.lock().unwrap().order()
    }

    /// 命中路径必须把页挪到链表头——这是 LRU 的立身之本
    #[test]
    fn test_hit_moves_page_to_head() {
        let bp = setup("head_move");
        fill(&bp);

        assert_eq!(order(&bp)[0], 63, "刚装入的 63 应在链表头");
        assert_eq!(*order(&bp).last().unwrap(), 0, "最早装入的 0 应在链表尾");

        drop(bp.fetch_page(0).unwrap());

        assert_eq!(order(&bp)[0], 0, "访问过的 0 应被挪到链表头");
        assert_eq!(*order(&bp).last().unwrap(), 1, "尾部应顺延到页 1");
        assert_eq!(pool_len(&bp), BUFFER_POOL_SIZE, "命中不该改变池的大小");
    }

    /// 核心用例：刚被访问过的页不能被淘汰，哪怕它是最早装进来的。
    /// 这正是 FIFO 做不到、LRU 能做到的那一步。
    #[test]
    fn test_lru_keeps_recently_used_page() {
        let bp = setup("lru_keep");
        fill(&bp);

        // 页 0 是最早装入的（FIFO 下第一个死），现在访问它一次
        drop(bp.fetch_page(0).unwrap());

        drop(bp.fetch_page(64).unwrap());

        assert!(has_page(&bp, 0), "刚访问过的页 0 不该被淘汰");
        assert!(!has_page(&bp, 1), "应淘汰最久没被访问的页 1");
        assert!(has_page(&bp, 64));
        assert_eq!(pool_len(&bp), BUFFER_POOL_SIZE);
    }

    /// 没人复用时按装入先后淘汰（这时 LRU 和 FIFO 表现一致，是同一件事）
    #[test]
    fn test_lru_evicts_in_load_order_without_reuse() {
        let bp = setup("lru_order");
        fill(&bp);

        drop(bp.fetch_page(64).unwrap());
        assert!(!has_page(&bp, 0), "未复用时最先淘汰最早的页 0");

        drop(bp.fetch_page(65).unwrap());
        assert!(!has_page(&bp, 1), "接着淘汰页 1");
        assert_eq!(pool_len(&bp), BUFFER_POOL_SIZE);
    }

    /// 被钉住的页（外部正持有）跳过：淘汰不能只砍链表尾，得往回找
    #[test]
    fn test_pinned_page_is_skipped() {
        let bp = setup("pinned");
        fill(&bp);

        // 先 pin 住页 0（这会把它挪到 head），再把 1..63 逐个访问一遍，
        // 于是 0 重新被压回链表尾——现在"最久没访问"和"被钉住"同时落在它身上
        let pinned = bp.fetch_page(0).unwrap();
        for pid in 1..BUFFER_POOL_SIZE as u32 {
            drop(bp.fetch_page(pid).unwrap());
        }
        assert_eq!(*order(&bp).last().unwrap(), 0, "页 0 应被压在链表尾");

        drop(bp.fetch_page(64).unwrap());

        assert!(has_page(&bp, 0), "钉住的页不能被淘汰");
        assert!(!has_page(&bp, 1), "应跳过页 0、淘汰次旧的页 1");
        assert_eq!(pool_len(&bp), BUFFER_POOL_SIZE);

        drop(pinned);
    }

    /// 单线程下的正面证据：热点页每轮都被访问，200 轮装入后仍然在池里。
    /// 这个测试不需要任何并发，直接对应我们引擎的实际运行方式。
    #[test]
    fn test_hot_page_survives_200_evictions() {
        let bp = setup("hot_single_thread");
        fill(&bp);

        for i in 0..200u32 {
            drop(bp.fetch_page(0).unwrap()); // 每轮先摸一下热点页
            drop(bp.fetch_page(64 + i).unwrap()); // 再装入一个新页，挤掉一个冷页
            assert!(has_page(&bp, 0), "第 {} 轮时热点页 0 被淘汰了", i);
        }

        assert_eq!(pool_len(&bp), BUFFER_POOL_SIZE);
    }

    /// 槽位不会随装入次数无限增长：淘汰出来的槽必须被复用
    #[test]
    fn test_slot_array_does_not_grow() {
        let bp = setup("slot_reuse");
        fill(&bp);

        for pid in 64..64 + 500u32 {
            drop(bp.fetch_page(pid).unwrap());
        }

        let lru = bp.lru.lock().unwrap();
        assert_eq!(lru.map.len(), BUFFER_POOL_SIZE);
        assert_eq!(
            lru.slots.len(),
            BUFFER_POOL_SIZE,
            "槽位数组应稳定在 64 个，不能越装越长"
        );
        assert!(lru.free.is_empty(), "池满时不该有空闲槽");
    }
}
