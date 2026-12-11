use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Mutex;

use super::log_record::{
    crc32, LogRecord, CRC_FIELD_OFFSET, CRC_SIZE, FRAME_HEADER_SIZE, LEN_PREFIX_SIZE, LSN_FIELD_OFFSET,
};
use super::lsn::{Lsn, INVALID_LSN};
use crate::config::LOG_FILE;

struct LogBuffer {
    buf: Vec<u8>,
    curr_lsn: Lsn,
    flushed_lsn: Lsn,
}

pub struct LogManager {
    log_buffer: Mutex<LogBuffer>,
    file: Mutex<File>,
}

impl LogManager {
    /// 打开默认日志文件
    pub fn new() -> std::io::Result<Self> {
        Self::from_path(LOG_FILE)
    }

    /// 打开指定路径并修复尾部
    pub fn from_path(path: &str) -> std::io::Result<Self> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)?;

        let recovered_lsn = Self::scan_and_repair(&mut file)?;

        Ok(Self {
            log_buffer: Mutex::new(LogBuffer {
                buf: Vec::new(),
                curr_lsn: recovered_lsn,
                flushed_lsn: recovered_lsn,
            }),
            file: Mutex::new(file),
        })
    }

    /// 扫到损坏边界并截断
    fn scan_and_repair(file: &mut File) -> std::io::Result<Lsn> {
        file.seek(SeekFrom::Start(0))?;
        let mut offset: Lsn = 0;
        let file_len = file.metadata()?.len();

        loop {
            let mut head = [0u8; FRAME_HEADER_SIZE];
            match file.read_exact(&mut head) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
            let body_len = u32::from_le_bytes(head[0..LEN_PREFIX_SIZE].try_into().unwrap()) as usize;
            let stored_crc =
                u32::from_le_bytes(head[LEN_PREFIX_SIZE..FRAME_HEADER_SIZE].try_into().unwrap());

            if body_len as u64 > file_len.saturating_sub(offset + FRAME_HEADER_SIZE as Lsn) {
                break;
            }

            let mut body = vec![0u8; body_len];
            match file.read_exact(&mut body) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }

            if crc32(&body) != stored_crc {
                break;
            }
            if LogRecord::deserialize_body(&body).is_err() {
                break;
            }

            offset += FRAME_HEADER_SIZE as Lsn + body_len as Lsn;
        }

        if offset < file_len {
            file.set_len(offset)?;
        }

        Ok(offset)
    }

    /// 追加一条日志到内存缓冲
    pub fn append(&self, record: &LogRecord) -> Lsn {
        let mut lb = self.log_buffer.lock().unwrap();

        let mut bytes = record.serialize(INVALID_LSN);
        let size = bytes.len() as Lsn;

        let lsn = lb.curr_lsn + size;

        bytes[LSN_FIELD_OFFSET..LSN_FIELD_OFFSET + 8].copy_from_slice(&lsn.to_le_bytes());

        let crc = crc32(&bytes[FRAME_HEADER_SIZE..]);
        bytes[CRC_FIELD_OFFSET..CRC_FIELD_OFFSET + CRC_SIZE].copy_from_slice(&crc.to_le_bytes());

        lb.buf.extend_from_slice(&bytes);
        lb.curr_lsn = lsn;
        lsn
    }

    /// 把日志落盘到指定 LSN
    pub fn flush_to(&self, lsn: Lsn) -> std::io::Result<()> {
        {
            let lb = self.log_buffer.lock().unwrap();
            if lb.flushed_lsn >= lsn {
                return Ok(());
            }
        }
        self.flush()
    }

    /// 缓冲全部落盘并 fsync
    pub fn flush(&self) -> std::io::Result<()> {
        let mut file = self.file.lock().unwrap();

        let (pending, pending_end_lsn) = {
            let mut lb = self.log_buffer.lock().unwrap();
            let taken = std::mem::take(&mut lb.buf);
            (taken, lb.curr_lsn)
        };

        if pending.is_empty() {
            return Ok(());
        }

        file.seek(SeekFrom::End(0))?;
        file.write_all(&pending)?;
        file.sync_all()?;

        self.log_buffer.lock().unwrap().flushed_lsn = pending_end_lsn;
        Ok(())
    }

    /// 返回已落盘的 LSN
    pub fn flushed_lsn(&self) -> Lsn {
        self.log_buffer.lock().unwrap().flushed_lsn
    }

    /// 返回已产生的总字节数
    pub fn curr_lsn(&self) -> Lsn {
        self.log_buffer.lock().unwrap().curr_lsn
    }

    /// 读出全部有效记录
    pub fn read_all(path: &str) -> std::io::Result<Vec<(Lsn, LogRecord)>> {
        let mut file = OpenOptions::new().read(true).open(path)?;
        file.seek(SeekFrom::Start(0))?;
        let file_len = file.metadata()?.len();
        let mut offset: u64 = 0;

        let mut out = Vec::new();
        loop {
            let mut head = [0u8; FRAME_HEADER_SIZE];
            match file.read_exact(&mut head) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
            let body_len = u32::from_le_bytes(head[0..LEN_PREFIX_SIZE].try_into().unwrap()) as usize;
            let stored_crc =
                u32::from_le_bytes(head[LEN_PREFIX_SIZE..FRAME_HEADER_SIZE].try_into().unwrap());

            if body_len as u64 > file_len.saturating_sub(offset + FRAME_HEADER_SIZE as u64) {
                break;
            }

            let mut body = vec![0u8; body_len];
            match file.read_exact(&mut body) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }

            if crc32(&body) != stored_crc {
                break;
            }

            let (record, lsn) = LogRecord::deserialize_body(&body)?;
            out.push((lsn, record));
            offset += FRAME_HEADER_SIZE as u64 + body_len as u64;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成测试用日志路径
    fn temp_log(name: &str) -> String {
        let _ = std::fs::create_dir_all("./data");
        let path = format!("./data/{}", name);
        let _ = std::fs::remove_file(&path);
        path
    }

    /// 测试 LSN 就是字节偏移
    #[test]
    fn test_append_lsn_is_byte_offset() {
        let path = temp_log("test_offset.log");
        let lm = LogManager::from_path(&path).unwrap();

        let r1 = LogRecord::Begin { txn_id: 1 };
        let l1 = lm.append(&r1);
        assert_eq!(l1, r1.serialized_len() as Lsn);

        let r2 = LogRecord::Commit { txn_id: 1 };
        let l2 = lm.append(&r2);
        assert_eq!(l2, l1 + r2.serialized_len() as Lsn);
        assert!(l2 > l1);
        assert_eq!(lm.curr_lsn(), l2);

        let _ = std::fs::remove_file(&path);
    }

    /// 测试追加只进内存
    #[test]
    fn test_append_is_memory_only_until_flush() {
        let path = temp_log("test_buffer.log");
        let lm = LogManager::from_path(&path).unwrap();

        let lsn = lm.append(&LogRecord::Begin { txn_id: 1 });
        lm.append(&LogRecord::Update {
            txn_id: 1, prev_lsn: lsn, page_id: 5, offset: 8,
            before: b"aa".to_vec(), after: b"bb".to_vec(),
        });
        lm.append(&LogRecord::Commit { txn_id: 1 });

        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        assert_eq!(lm.flushed_lsn(), INVALID_LSN);

        lm.flush().unwrap();

        let size = std::fs::metadata(&path).unwrap().len();
        assert_eq!(size, lm.curr_lsn());
        assert_eq!(lm.flushed_lsn(), lm.curr_lsn());

        let _ = std::fs::remove_file(&path);
    }

    /// 测试 flush_to 推进落盘位置
    #[test]
    fn test_flush_to_advances_persisted_lsn() {
        let path = temp_log("test_flush_to.log");
        let lm = LogManager::from_path(&path).unwrap();

        let l1 = lm.append(&LogRecord::Begin { txn_id: 1 });
        let l2 = lm.append(&LogRecord::Commit { txn_id: 1 });

        lm.flush_to(l1).unwrap();
        assert!(lm.flushed_lsn() >= l1);

        lm.flush_to(l2).unwrap();
        assert!(lm.flushed_lsn() >= l2);

        let _ = std::fs::remove_file(&path);
    }

    /// 测试落盘后能全量读回
    #[test]
    fn test_read_all_after_flush() {
        let path = temp_log("test_read_all.log");
        let lm = LogManager::from_path(&path).unwrap();

        lm.append(&LogRecord::Begin { txn_id: 1 });
        lm.append(&LogRecord::Update {
            txn_id: 1, prev_lsn: 0, page_id: 5, offset: 8,
            before: b"aa".to_vec(), after: b"bb".to_vec(),
        });
        lm.append(&LogRecord::Commit { txn_id: 1 });
        lm.flush().unwrap();

        let records = LogManager::read_all(&path).unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[2].1, LogRecord::Commit { txn_id: 1 });
        assert!(records[0].0 < records[1].0 && records[1].0 < records[2].0);

        let _ = std::fs::remove_file(&path);
    }

    /// 测试重开后接着原偏移
    #[test]
    fn test_reopen_resumes_byte_offset() {
        let path = temp_log("test_reopen.log");
        let last_lsn;
        {
            let lm = LogManager::from_path(&path).unwrap();
            lm.append(&LogRecord::Begin { txn_id: 1 });
            last_lsn = lm.append(&LogRecord::Commit { txn_id: 1 });
            lm.flush().unwrap();
        }
        let lm2 = LogManager::from_path(&path).unwrap();
        assert_eq!(lm2.curr_lsn(), last_lsn);
        let next = lm2.append(&LogRecord::Begin { txn_id: 2 });
        assert!(next > last_lsn);

        let _ = std::fs::remove_file(&path);
    }

    /// 测试 CRC 损坏处停止
    #[test]
    fn test_read_all_detects_crc_corruption() {
        let path = temp_log("test_crc.log");
        {
            let lm = LogManager::from_path(&path).unwrap();
            lm.append(&LogRecord::Begin { txn_id: 1 });
            lm.append(&LogRecord::Commit { txn_id: 1 });
            lm.flush().unwrap();
        }
        {
            let mut data = std::fs::read(&path).unwrap();
            let first_body_len = u32::from_le_bytes(data[0..LEN_PREFIX_SIZE].try_into().unwrap()) as usize;
            let second_frame_start = FRAME_HEADER_SIZE + first_body_len;
            let corrupt = second_frame_start + FRAME_HEADER_SIZE + 1;
            data[corrupt] ^= 0xFF;
            std::fs::write(&path, &data).unwrap();
        }
        let records = LogManager::read_all(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1, LogRecord::Begin { txn_id: 1 });

        let _ = std::fs::remove_file(&path);
    }

    /// 测试超大帧长被拒
    #[test]
    fn test_scan_rejects_body_len_larger_than_remaining() {
        let path = temp_log("test_huge_body_len.log");
        let mut frame = Vec::new();
        frame.extend_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, &frame).unwrap();

        let lm = LogManager::from_path(&path).unwrap();
        assert_eq!(lm.curr_lsn(), 0, "损坏帧不应贡献任何 LSN");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            0,
            "损坏尾应被截断到最后一个有效边界"
        );

        let _ = std::fs::remove_file(&path);
    }
}
