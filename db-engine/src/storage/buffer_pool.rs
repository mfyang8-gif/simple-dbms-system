use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::config::BUFFER_POOL_SIZE;
use crate::recovery::log_manager::LogManager;
use crate::storage::disk_manager::DiskManager;
use crate::storage::page::Page;
use crate::storage::page_header::PageHeader;

pub type SharedPage = Arc<RwLock<Page>>;

struct Slot {
    page_id: u32,
    page: SharedPage,
    prev: Option<usize>,
    next: Option<usize>,
}

struct LruIndex {
    map: HashMap<u32, usize>,
    slots: Vec<Option<Slot>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl LruIndex {
    /// 建一个空索引
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            slots: Vec::with_capacity(BUFFER_POOL_SIZE),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    /// 取指定槽位
    fn slot(&self, idx: usize) -> &Slot {
        self.slots[idx]
            .as_ref()
            .expect("LRU 索引不一致：map 指向了一个空槽")
    }

    /// 把节点从链表摘下
    fn unlink(&mut self, idx: usize) {
        let (prev, next) = {
            let s = self.slot(idx);
            (s.prev, s.next)
        };
        match prev {
            Some(p) => self.slots[p].as_mut().unwrap().next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.slots[n].as_mut().unwrap().prev = prev,
            None => self.tail = prev,
        }
    }

    /// 节点挂到链表头
    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let s = self.slots[idx].as_mut().unwrap();
            s.prev = None;
            s.next = old_head;
        }
        match old_head {
            Some(h) => self.slots[h].as_mut().unwrap().prev = Some(idx),
            None => self.tail = Some(idx),
        }
        self.head = Some(idx);
    }

    /// 命中后挪到链表头
    fn touch(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    /// 装入新页并挂头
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

    /// 摘链并回收槽位
    fn remove(&mut self, idx: usize) -> SharedPage {
        self.unlink(idx);
        let slot = self.slots[idx]
            .take()
            .expect("LRU 索引不一致：要删的槽是空的");
        self.map.remove(&slot.page_id);
        self.free.push(idx);
        slot.page
    }

    /// 从尾部找一个可淘汰的页
    fn pop_lru_victim(&mut self) -> std::io::Result<(u32, SharedPage)> {
        let mut cur = self.tail;
        while let Some(idx) = cur {
            let (prev, page_id, unpinned) = {
                let s = self.slot(idx);
                (s.prev, s.page_id, Arc::strong_count(&s.page) == 1)
            };
            if unpinned {
                let page = self.remove(idx);
                return Ok((page_id, page));
            }
            cur = prev;
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "LRU eviction failed: all pages are pinned",
        ))
    }

    /// 按访问顺序列出页号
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

pub struct BufferPool {
    lru: Mutex<LruIndex>,
    disk_manager: Mutex<DiskManager>,
    log_manager: Arc<LogManager>,
    load_lock: Mutex<()>,
}

impl BufferPool {
    /// 新建缓冲池
    pub fn new(disk_manager: DiskManager, log_manager: Arc<LogManager>) -> Self {
        Self {
            lru: Mutex::new(LruIndex::new()),
            disk_manager: Mutex::new(disk_manager),
            log_manager,
            load_lock: Mutex::new(()),
        }
    }

    /// 暴露日志管理器
    pub fn log_manager(&self) -> &Arc<LogManager> {
        &self.log_manager
    }

    /// 取页，未命中则读盘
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

    /// 把所有脏页刷盘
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

    /// 淘汰旧页后读入新页
    fn load_page_from_disk(&self, page_id: u32) -> std::io::Result<()> {
        let _loading = self.load_lock.lock().unwrap();

        {
            let lru = self.lru.lock().unwrap();
            if lru.map.contains_key(&page_id) {
                return Ok(());
            }
        }

        let victim = {
            let mut lru = self.lru.lock().unwrap();
            if lru.map.len() >= BUFFER_POOL_SIZE {
                Some(lru.pop_lru_victim()?)
            } else {
                None
            }
        };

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

        let mut lru = self.lru.lock().unwrap();
        if lru.map.contains_key(&page_id) {
            return Ok(());
        }
        lru.insert_front(page_id, Arc::new(RwLock::new(page)));
        Ok(())
    }

    /// 写盘前先把日志刷到 pageLSN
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

    /// 建一组独立文件的测试池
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

    /// 把池装满
    fn fill(bp: &BufferPool) {
        for pid in 0..BUFFER_POOL_SIZE as u32 {
            drop(bp.fetch_page(pid).unwrap());
        }
        assert_eq!(bp.lru.lock().unwrap().map.len(), BUFFER_POOL_SIZE);
    }

    /// 判断池里是否有该页
    fn has_page(bp: &BufferPool, pid: u32) -> bool {
        bp.lru.lock().unwrap().map.contains_key(&pid)
    }

    /// 返回池中页数
    fn pool_len(bp: &BufferPool) -> usize {
        bp.lru.lock().unwrap().map.len()
    }

    /// 返回链表访问顺序
    fn order(bp: &BufferPool) -> Vec<u32> {
        bp.lru.lock().unwrap().order()
    }

    /// 测试命中会把页移到表头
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

    /// 测试近期用过的页不被淘汰
    #[test]
    fn test_lru_keeps_recently_used_page() {
        let bp = setup("lru_keep");
        fill(&bp);

        drop(bp.fetch_page(0).unwrap());

        drop(bp.fetch_page(64).unwrap());

        assert!(has_page(&bp, 0), "刚访问过的页 0 不该被淘汰");
        assert!(!has_page(&bp, 1), "应淘汰最久没被访问的页 1");
        assert!(has_page(&bp, 64));
        assert_eq!(pool_len(&bp), BUFFER_POOL_SIZE);
    }

    /// 测试无复用时按装入顺序淘汰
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

    /// 测试被钉住的页会被跳过
    #[test]
    fn test_pinned_page_is_skipped() {
        let bp = setup("pinned");
        fill(&bp);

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

    /// 测试热点页扛住 200 轮淘汰
    #[test]
    fn test_hot_page_survives_200_evictions() {
        let bp = setup("hot_single_thread");
        fill(&bp);

        for i in 0..200u32 {
            drop(bp.fetch_page(0).unwrap());
            drop(bp.fetch_page(64 + i).unwrap());
            assert!(has_page(&bp, 0), "第 {} 轮时热点页 0 被淘汰了", i);
        }

        assert_eq!(pool_len(&bp), BUFFER_POOL_SIZE);
    }

    /// 测试槽位数组不会一直增长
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
