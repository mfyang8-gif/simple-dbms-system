use crate::config::PAGE_SIZE;

#[derive(Debug)]
pub struct Page {
    pub id: u32,
    pub data: [u8; PAGE_SIZE],
    pub is_dirty: bool,
}

impl Page {
    /// 按页号建一个全零页
    pub fn new(id: u32) -> Self {
        Self {
            id,
            data: [0u8; PAGE_SIZE],
            is_dirty: false,
        }
    }
    /// 读页内指定区间的字节
    pub fn read_data(&self, offset: usize, len: usize) -> &[u8] {
        &self.data[offset..offset + len]
    }

    /// 写入字节并标记脏页
    pub fn write_data(&mut self, offset: usize, buf: &[u8]) {
        self.data[offset..offset + buf.len()].copy_from_slice(buf);
        self.is_dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试写入后能原样读回
    #[test]
    fn test_page_write_and_read() {
        let mut page = Page::new(0);
        assert!(!page.is_dirty);

        page.write_data(0, b"Hello DBMS");
        assert!(page.is_dirty);
        assert_eq!(page.read_data(0, 10), b"Hello DBMS");
    }

    /// 测试按偏移写入不越界
    #[test]
    fn test_page_write_at_offset() {
        let mut page = Page::new(1);
        page.write_data(100, &[0xFF, 0xAA, 0xBB]);
        assert_eq!(page.read_data(100, 3), &[0xFF, 0xAA, 0xBB]);
        assert_eq!(page.data[99], 0);
        assert_eq!(page.data[103], 0);
    }
}
