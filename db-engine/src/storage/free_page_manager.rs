use crate::config::PAGE_SIZE;
use crate::storage::buffer_pool::BufferPool;

pub struct FreePageManager {
    bitmap: Vec<u8>,
    max_pages: u32,
    bitmap_offset: u64,
}

impl FreePageManager {
    /// 新建位图管理器
    pub fn new(bitmap_offset: u64, max_pages: u32) -> Self {
        let bitmap_size = ((max_pages + 7) / 8) as usize;
        Self {
            bitmap: vec![0u8; bitmap_size],
            max_pages,
            bitmap_offset,
        }
    }

    /// 清空位图全部标空闲
    pub fn reset(&mut self) {
        self.bitmap.iter_mut().for_each(|b| *b = 0);
    }
    /// 返回可管理的页数
    pub fn total_pages(&self) -> u32 {
        self.max_pages
    }
    /// 从缓冲池读入位图
    pub fn load(&mut self, buffer_pool: &BufferPool) -> std::io::Result<()> {
        let bitmap_size = self.bitmap.len();
        let mut offset_in_file = self.bitmap_offset;
        let mut offset_in_bitmap = 0;

        while offset_in_bitmap < bitmap_size {
            let remaining = bitmap_size - offset_in_bitmap;
            let page_id = (offset_in_file / PAGE_SIZE as u64) as u32;
            let page_offset = (offset_in_file % PAGE_SIZE as u64) as usize;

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

    /// 把位图写回缓冲池
    pub fn flush(&mut self, buffer_pool: &BufferPool) -> std::io::Result<()> {
        let bitmap_size = self.bitmap.len();
        let mut offset_in_file = self.bitmap_offset;
        let mut offset_in_bitmap = 0;

        while offset_in_bitmap < bitmap_size {
            let remaining = bitmap_size - offset_in_bitmap;

            let page_id = (offset_in_file / PAGE_SIZE as u64) as u32;
            let page_offset = (offset_in_file % PAGE_SIZE as u64) as usize;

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

    /// 标记某页已使用
    pub fn mark_used(&mut self, page_id: u32) {
        assert!(page_id < self.max_pages, "page_id {} out of range", page_id);
        let byte_index = (page_id / 8) as usize;
        let bit_index = page_id % 8;
        self.bitmap[byte_index] |= 1 << bit_index;
    }

    /// 标记某页空闲
    pub fn mark_free(&mut self, page_id: u32) {
        assert!(page_id < self.max_pages, "page_id {} out of range", page_id);
        let byte_index = (page_id / 8) as usize;
        let bit_index = page_id % 8;
        self.bitmap[byte_index] &= !(1 << bit_index);
    }

    /// 判断某页是否空闲
    pub fn is_free(&self, page_id: u32) -> bool {
        assert!(page_id < self.max_pages, "page_id {} out of range", page_id);
        let byte_index = (page_id / 8) as usize;
        let bit_index = page_id % 8;
        (self.bitmap[byte_index] >> bit_index) & 1 == 0
    }

    /// 找第一个空闲页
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

    /// 生成测试用的库与日志路径
    fn temp_paths(name: &str) -> (String, String) {
        let _ = std::fs::create_dir_all("./data");
        let db = format!("./data/{}.db", name);
        let log = format!("./data/{}.log", name);
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&log);
        (db, log)
    }

    /// 建一个 4 页的测试缓冲池
    fn open_pool(db: &str, log: &str) -> Arc<BufferPool> {
        let file = OpenOptions::new()
            .read(true).write(true).create(true).open(db).unwrap();
        let mut dm = DiskManager::from_file(file);
        dm.preallocate(4).unwrap();
        let lm = Arc::new(LogManager::from_path(log).unwrap());
        Arc::new(BufferPool::new(dm, lm))
    }

    /// 测试位图跨页读写不越界
    #[test]
    fn test_unaligned_bitmap_offset_across_pages() {
        let (db, log) = temp_paths("test_fpm_unaligned");
        let bp = open_pool(&db, &log);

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
