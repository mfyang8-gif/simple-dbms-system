// src/storage/free_page_manager.rs
//
// 【模块职责】
// 管理哪些页是空闲的，用于快速分配新页。
// 类比 Java：类似于一个全局的空闲资源池。
//
// 【架构原则】
// BufferPool 是所有磁盘 I/O 的唯一入口。
// FreePageManager 不直接持有 DiskManager，
// 而是通过 BufferPool 读写位图所在的页，保证缓存一致性。

use crate::config::PAGE_SIZE;
use crate::storage::buffer_pool::BufferPool;

/// 空闲页管理器：用位图管理哪些页是空的
pub struct FreePageManager {
    /// 位图数据：1 bit = 1 页，0=空闲，1=已使用
    bitmap: Vec<u8>,
    /// 最大管理的页数
    max_pages: u32,
    /// 位图在文件中的起始偏移量（当前配置为 PAGE_SIZE，即位图独占第 1 页，与页边界对齐）
    bitmap_offset: u64,
    
    
}

impl FreePageManager {
    /// 创建新的空闲页管理器
    pub fn new(bitmap_offset: u64, max_pages: u32) -> Self {
        let bitmap_size = ((max_pages + 7) / 8) as usize;
        Self {
            bitmap: vec![0u8; bitmap_size],
            max_pages,
            bitmap_offset,
        }
    }

    /// 清空位图，全部标记为“空闲”。
    /// 只在恢复期重建派生状态时使用：位图不是权威数据，Catalog 才是。
    pub fn reset(&mut self) {
        self.bitmap.iter_mut().for_each(|b| *b = 0);
    }
    pub fn total_pages(&self) -> u32 {
        self.max_pages
    }
    /// 从 BufferPool 加载位图到内存
    ///
    /// 通过 BufferPool 获取位图所在的页，从中拷贝位图数据。
    /// 当前配置下 max_pages=1024，位图仅 128 字节，不会跨页。
    pub fn load(&mut self, buffer_pool: &BufferPool) -> std::io::Result<()> {
        let bitmap_size = self.bitmap.len();
        let mut offset_in_file = self.bitmap_offset;
        let mut offset_in_bitmap = 0;

        while offset_in_bitmap < bitmap_size {
            let remaining = bitmap_size - offset_in_bitmap;
            let page_id = (offset_in_file / PAGE_SIZE as u64) as u32;
            let page_offset = (offset_in_file % PAGE_SIZE as u64) as usize;

            // 本轮最多读到本页末尾：bitmap_offset 非页对齐时，
            // 按整页算长度会越过页边界，read_data 直接 panic。
            let read_len = remaining.min(PAGE_SIZE - page_offset);

            let page_ref = buffer_pool.fetch_page(page_id)?;
            let page = page_ref.read().unwrap();
            let page_data = page.read_data(page_offset, read_len);

            self.bitmap[offset_in_bitmap..offset_in_bitmap + read_len]
                .copy_from_slice(page_data);

            offset_in_file += read_len as u64;
            offset_in_bitmap += read_len;
        }

        Ok(())
    }

    /// 将内存中的位图写回 BufferPool 中对应的页
    ///
    /// 不直接写磁盘，而是修改 BufferPool 中的页并标记脏页，
    /// 由 BufferPool.flush() 统一刷盘。
    pub fn flush(&mut self, buffer_pool: &BufferPool) -> std::io::Result<()> {
        let bitmap_size = self.bitmap.len();
        let mut offset_in_file = self.bitmap_offset;
        let mut offset_in_bitmap = 0;

        while offset_in_bitmap < bitmap_size {
            let remaining = bitmap_size - offset_in_bitmap;

            let page_id = (offset_in_file / PAGE_SIZE as u64) as u32;
            let page_offset = (offset_in_file % PAGE_SIZE as u64) as usize;

            // 与 load 对称：本轮最多写到本页末尾
            let write_len = remaining.min(PAGE_SIZE - page_offset);

            let page_ref = buffer_pool.fetch_page(page_id)?;
            let mut page = page_ref.write().unwrap();
            page.write_data(
                page_offset,
                &self.bitmap[offset_in_bitmap..offset_in_bitmap + write_len],
            );

            offset_in_file += write_len as u64;
            offset_in_bitmap += write_len;
        }

        Ok(())
    }

    /// 标记指定页为已使用
    pub fn mark_used(&mut self, page_id: u32) {
        assert!(page_id < self.max_pages, "page_id {} out of range", page_id);
        let byte_index = (page_id / 8) as usize;
        let bit_index = page_id % 8;
        self.bitmap[byte_index] |= 1 << bit_index;
    }

    /// 标记指定页为空闲
    pub fn mark_free(&mut self, page_id: u32) {
        assert!(page_id < self.max_pages, "page_id {} out of range", page_id);
        let byte_index = (page_id / 8) as usize;
        let bit_index = page_id % 8;
        self.bitmap[byte_index] &= !(1 << bit_index);
    }

    /// 检查指定页是否空闲
    pub fn is_free(&self, page_id: u32) -> bool {
        assert!(page_id < self.max_pages, "page_id {} out of range", page_id);
        let byte_index = (page_id / 8) as usize;
        let bit_index = page_id % 8;
        (self.bitmap[byte_index] >> bit_index) & 1 == 0
    }

    /// 查找第一个空闲页
    pub fn find_free_page(&self) -> Option<u32> {
        for page_id in 0..self.max_pages {
            if self.is_free(page_id) {
                return Some(page_id);
            }
        }
        None
    }

    /// 统计空闲页数
    pub fn count_free_pages(&self) -> u32 {
        (0..self.max_pages).filter(|&i| self.is_free(i)).count() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::log_manager::LogManager;
    use crate::storage::disk_manager::DiskManager;
    use std::fs::OpenOptions;
    use std::sync::Arc;

    fn temp_paths(name: &str) -> (String, String) {
        let _ = std::fs::create_dir_all("./data");
        let db = format!("./data/{}.db", name);
        let log = format!("./data/{}.log", name);
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&log);
        (db, log)
    }

    fn open_pool(db: &str, log: &str) -> Arc<BufferPool> {
        let file = OpenOptions::new()
            .read(true).write(true).create(true).open(db).unwrap();
        let mut dm = DiskManager::from_file(file);
        dm.preallocate(4).unwrap();
        let lm = Arc::new(LogManager::from_path(log).unwrap());
        Arc::new(BufferPool::new(dm, lm))
    }

    /// 位图起点非页对齐、且位图跨多页时，load / flush 不得越过页边界。
    /// 触发条件：bitmap_offset % PAGE_SIZE != 0 且位图长度超过 PAGE_SIZE - page_offset。
    #[test]
    fn test_unaligned_bitmap_offset_across_pages() {
        let (db, log) = temp_paths("test_fpm_unaligned");
        let bp = open_pool(&db, &log);

        // 起点 100（非页对齐）+ 65536 页位图 = 8192 字节，横跨 3 个物理页
        let mut fpm = FreePageManager::new(100, 65536);
        assert_eq!(fpm.bitmap.len(), 8192);
        for (i, b) in fpm.bitmap.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let expected = fpm.bitmap.clone();

        fpm.flush(&bp).unwrap();
        bp.flush().unwrap();

        fpm.reset();
        assert!(fpm.bitmap.iter().all(|&b| b == 0));
        fpm.load(&bp).unwrap();
        assert_eq!(fpm.bitmap, expected, "跨页往返后位图内容必须逐字节一致");

        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&log);
    }
}