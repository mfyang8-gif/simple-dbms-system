use std::fs::File;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};

use crate::config::{DB_FILE, PAGE_SIZE};

pub struct DiskManager {
    file: File,
}

impl DiskManager {
    /// 打开默认数据库文件
    pub fn new() -> std::io::Result<Self> {
        Self::open_at(DB_FILE)
    }

    /// 打开或创建指定路径的库文件
    pub fn open_at(path: &str) -> std::io::Result<Self> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)?;

        Ok(Self { file })
    }

    /// 用已有文件句柄构造管理器
    pub fn from_file(file: File) -> Self {
        Self { file }
    }

    /// 按页号读一整页
    pub fn read_page(&mut self, page_id: u32, buffer: &mut [u8]) -> std::io::Result<()> {
        self.ensure_page_exists(page_id)?;
        let offset = page_id as u64 * PAGE_SIZE as u64;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buffer)?;
        Ok(())
    }

    /// 预分配若干空页
    pub fn preallocate(&mut self, num_pages: u32) -> std::io::Result<()> {
        let zeros = [0u8; PAGE_SIZE];
        for page_id in 0..num_pages {
            self.write_page(page_id, &zeros)?;
        }
        Ok(())
    }

    /// 页不存在时补零扩展文件
    fn ensure_page_exists(&mut self, page_id: u32) -> std::io::Result<()> {
        let file_len = self.file.metadata()?.len();
        let needed_size = (page_id as u64 + 1) * PAGE_SIZE as u64;

        if file_len < needed_size {
            let zeros = [0u8; PAGE_SIZE];
            let current_pages = (file_len / PAGE_SIZE as u64) as u32;
            for pid in current_pages..=page_id {
                self.write_page(pid, &zeros)?;
            }
        }

        Ok(())
    }

    /// 按页号写一整页并刷盘
    pub fn write_page(&mut self, page_id: u32, buffer: &[u8]) -> std::io::Result<()> {
        let offset = page_id as u64 * PAGE_SIZE as u64;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(buffer)?;
        self.file.flush()?;
        Ok(())
    }

    /// 返回文件字节数
    pub fn file_size(&self) -> std::io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
    /// 判断文件是否为空
    pub fn is_empty(&self) -> std::io::Result<bool> {
        Ok(self.file.metadata()?.len() == 0)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 测试写页后能原样读回
    #[test]
    fn test_disk_manager_write_and_read() {
        let test_file = "./data/test_dm.db";
        let _ = fs::remove_file(test_file);
        fs::create_dir_all("./data").unwrap();

        let mut dm = {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(test_file)
                .unwrap();
            DiskManager { file }
        };

        let write_data = [0xAA; PAGE_SIZE];
        dm.write_page(0, &write_data).unwrap();

        let mut read_buf = [0u8; PAGE_SIZE];
        dm.read_page(0, &mut read_buf).unwrap();
        assert_eq!(read_buf, write_data);

        let _ = fs::remove_file(test_file);
    }
}
