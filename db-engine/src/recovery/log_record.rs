use crate::recovery::lsn::{Lsn, INVALID_LSN};
use crate::types::PageId;

pub type TxnId = u64;

pub const LEN_PREFIX_SIZE: usize = 4;

pub const CRC_SIZE: usize = 4;

pub const FRAME_HEADER_SIZE: usize = LEN_PREFIX_SIZE + CRC_SIZE;

pub const CRC_FIELD_OFFSET: usize = LEN_PREFIX_SIZE;

pub const LSN_FIELD_OFFSET: usize = FRAME_HEADER_SIZE + 1;

const TAG_BEGIN: u8 = 1;
const TAG_COMMIT: u8 = 2;
const TAG_ABORT: u8 = 3;
const TAG_END: u8 = 4;
const TAG_UPDATE: u8 = 5;
const TAG_COMPENSATE: u8 = 6;
const TAG_CHECKPOINT: u8 = 7;

#[derive(Debug, Clone, PartialEq)]
pub enum LogRecord {
    Begin { txn_id: TxnId },
    Commit { txn_id: TxnId },
    Abort { txn_id: TxnId },
    End { txn_id: TxnId },
    Update {
        txn_id: TxnId,
        prev_lsn: Lsn,
        page_id: PageId,
        offset: u16,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    Compensate {
        txn_id: TxnId,
        prev_lsn: Lsn,
        page_id: PageId,
        offset: u16,
        before: Vec<u8>,
        undo_next_lsn: Lsn,
    },
    Checkpoint {
        active_txns: Vec<(TxnId, Lsn)>,
        dirty_page_table: Vec<(PageId, Lsn)>,
    },
}

impl LogRecord {
    /// 序列化成完整日志帧
    pub fn serialize(&self, lsn: Lsn) -> Vec<u8> {
        let mut body = Vec::new();

        let tag: u8 = match self {
            LogRecord::Begin { .. } => TAG_BEGIN,
            LogRecord::Commit { .. } => TAG_COMMIT,
            LogRecord::Abort { .. } => TAG_ABORT,
            LogRecord::End { .. } => TAG_END,
            LogRecord::Update { .. } => TAG_UPDATE,
            LogRecord::Compensate { .. } => TAG_COMPENSATE,
            LogRecord::Checkpoint { .. } => TAG_CHECKPOINT,
        };
        body.push(tag);
        body.extend_from_slice(&lsn.to_le_bytes());

        match self {
            LogRecord::Begin { txn_id }
            | LogRecord::Commit { txn_id }
            | LogRecord::Abort { txn_id }
            | LogRecord::End { txn_id } => {
                body.extend_from_slice(&txn_id.to_le_bytes());
            }
            LogRecord::Update { txn_id, prev_lsn, page_id, offset, before, after } => {
                body.extend_from_slice(&txn_id.to_le_bytes());
                body.extend_from_slice(&prev_lsn.to_le_bytes());
                body.extend_from_slice(&page_id.to_le_bytes());
                body.extend_from_slice(&offset.to_le_bytes());
                push_bytes(&mut body, before);
                push_bytes(&mut body, after);
            }
            LogRecord::Compensate { txn_id, prev_lsn, page_id, offset, before, undo_next_lsn } => {
                body.extend_from_slice(&txn_id.to_le_bytes());
                body.extend_from_slice(&prev_lsn.to_le_bytes());
                body.extend_from_slice(&page_id.to_le_bytes());
                body.extend_from_slice(&offset.to_le_bytes());
                push_bytes(&mut body, before);
                body.extend_from_slice(&undo_next_lsn.to_le_bytes());
            }
            LogRecord::Checkpoint { active_txns, dirty_page_table } => {
                body.extend_from_slice(&(active_txns.len() as u32).to_le_bytes());
                for (txn_id, l) in active_txns {
                    body.extend_from_slice(&txn_id.to_le_bytes());
                    body.extend_from_slice(&l.to_le_bytes());
                }
                body.extend_from_slice(&(dirty_page_table.len() as u32).to_le_bytes());
                for (page_id, l) in dirty_page_table {
                    body.extend_from_slice(&page_id.to_le_bytes());
                    body.extend_from_slice(&l.to_le_bytes());
                }
            }
        }

        let crc = crc32(&body);
        let mut out = Vec::with_capacity(FRAME_HEADER_SIZE + body.len());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    /// 返回整帧字节数
    pub fn serialized_len(&self) -> usize {
        self.serialize(INVALID_LSN).len()
    }

    /// 从帧体还原记录与 LSN
    pub fn deserialize_body(body: &[u8]) -> std::io::Result<(LogRecord, Lsn)> {
        let mut pos = 0usize;
        let tag = read_u8(body, &mut pos)?;
        let lsn = read_u64(body, &mut pos)?;

        let record = match tag {
            TAG_BEGIN => LogRecord::Begin { txn_id: read_u64(body, &mut pos)? },
            TAG_COMMIT => LogRecord::Commit { txn_id: read_u64(body, &mut pos)? },
            TAG_ABORT => LogRecord::Abort { txn_id: read_u64(body, &mut pos)? },
            TAG_END => LogRecord::End { txn_id: read_u64(body, &mut pos)? },
            TAG_UPDATE => {
                let txn_id = read_u64(body, &mut pos)?;
                let prev_lsn = read_u64(body, &mut pos)?;
                let page_id = read_u32(body, &mut pos)?;
                let offset = read_u16(body, &mut pos)?;
                let before = read_bytes(body, &mut pos)?;
                let after = read_bytes(body, &mut pos)?;
                LogRecord::Update { txn_id, prev_lsn, page_id, offset, before, after }
            }
            TAG_COMPENSATE => {
                let txn_id = read_u64(body, &mut pos)?;
                let prev_lsn = read_u64(body, &mut pos)?;
                let page_id = read_u32(body, &mut pos)?;
                let offset = read_u16(body, &mut pos)?;
                let before = read_bytes(body, &mut pos)?;
                let undo_next_lsn = read_u64(body, &mut pos)?;
                LogRecord::Compensate { txn_id, prev_lsn, page_id, offset, before, undo_next_lsn }
            }
            TAG_CHECKPOINT => {
                let n = read_u32(body, &mut pos)? as usize;
                let mut active_txns = Vec::with_capacity(n);
                for _ in 0..n {
                    let txn_id = read_u64(body, &mut pos)?;
                    let l = read_u64(body, &mut pos)?;
                    active_txns.push((txn_id, l));
                }
                let m = read_u32(body, &mut pos)? as usize;
                let mut dirty_page_table = Vec::with_capacity(m);
                for _ in 0..m {
                    let page_id = read_u32(body, &mut pos)?;
                    let l = read_u64(body, &mut pos)?;
                    dirty_page_table.push((page_id, l));
                }
                LogRecord::Checkpoint { active_txns, dirty_page_table }
            }
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unknown log record tag {}", tag),
                ))
            }
        };

        Ok((record, lsn))
    }

    /// 取记录所属事务号
    pub fn txn_id(&self) -> Option<TxnId> {
        match self {
            LogRecord::Begin { txn_id }
            | LogRecord::Commit { txn_id }
            | LogRecord::Abort { txn_id }
            | LogRecord::End { txn_id }
            | LogRecord::Update { txn_id, .. }
            | LogRecord::Compensate { txn_id, .. } => Some(*txn_id),
            LogRecord::Checkpoint { .. } => None,
        }
    }

    /// 取记录涉及的页号
    pub fn page_id(&self) -> Option<PageId> {
        match self {
            LogRecord::Update { page_id, .. } | LogRecord::Compensate { page_id, .. } => Some(*page_id),
            _ => None,
        }
    }

    /// 取上一条日志的 LSN
    pub fn prev_lsn(&self) -> Lsn {
        match self {
            LogRecord::Update { prev_lsn, .. } | LogRecord::Compensate { prev_lsn, .. } => *prev_lsn,
            _ => INVALID_LSN,
        }
    }
}

/// 算标准 CRC-32 校验值
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 == 1 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// 先写长度再写字节
fn push_bytes(buf: &mut Vec<u8>, data: &[u8]) {
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(data);
}

/// 造一个截断错误
fn eof(what: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("log record truncated: {}", what))
}

/// 读 1 字节
fn read_u8(body: &[u8], pos: &mut usize) -> std::io::Result<u8> {
    if *pos + 1 > body.len() { return Err(eof("u8")); }
    let v = body[*pos];
    *pos += 1;
    Ok(v)
}

/// 读 2 字节
fn read_u16(body: &[u8], pos: &mut usize) -> std::io::Result<u16> {
    if *pos + 2 > body.len() { return Err(eof("u16")); }
    let v = u16::from_le_bytes(body[*pos..*pos + 2].try_into().unwrap());
    *pos += 2;
    Ok(v)
}

/// 读 4 字节
fn read_u32(body: &[u8], pos: &mut usize) -> std::io::Result<u32> {
    if *pos + 4 > body.len() { return Err(eof("u32")); }
    let v = u32::from_le_bytes(body[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    Ok(v)
}

/// 读 8 字节
fn read_u64(body: &[u8], pos: &mut usize) -> std::io::Result<u64> {
    if *pos + 8 > body.len() { return Err(eof("u64")); }
    let v = u64::from_le_bytes(body[*pos..*pos + 8].try_into().unwrap());
    *pos += 8;
    Ok(v)
}

/// 读长度前缀加内容
fn read_bytes(body: &[u8], pos: &mut usize) -> std::io::Result<Vec<u8>> {
    let len = read_u32(body, pos)? as usize;
    if *pos + len > body.len() { return Err(eof("bytes")); }
    let v = body[*pos..*pos + len].to_vec();
    *pos += len;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试 Update 往返
    #[test]
    fn test_update_roundtrip() {
        let rec = LogRecord::Update {
            txn_id: 7, prev_lsn: 42, page_id: 3, offset: 128,
            before: b"old".to_vec(), after: b"new-value".to_vec(),
        };
        let bytes = rec.serialize(43);
        let body = &bytes[FRAME_HEADER_SIZE..];
        let (restored, lsn) = LogRecord::deserialize_body(body).unwrap();
        assert_eq!(lsn, 43);
        assert_eq!(restored, rec);
    }

    /// 测试检查点往返
    #[test]
    fn test_checkpoint_roundtrip() {
        let rec = LogRecord::Checkpoint {
            active_txns: vec![(1, 10), (2, 20)],
            dirty_page_table: vec![(5, 15), (9, 18)],
        };
        let bytes = rec.serialize(99);
        let (restored, lsn) = LogRecord::deserialize_body(&bytes[FRAME_HEADER_SIZE..]).unwrap();
        assert_eq!(lsn, 99);
        assert_eq!(restored, rec);
    }

    /// 测试帧长与 LSN 取值无关
    #[test]
    fn test_serialized_len_independent_of_lsn() {
        let rec = LogRecord::Update {
            txn_id: 1, prev_lsn: 0, page_id: 2, offset: 4,
            before: b"aa".to_vec(), after: b"bbb".to_vec(),
        };
        assert_eq!(rec.serialized_len(), rec.serialize(0).len());
        assert_eq!(rec.serialized_len(), rec.serialize(123456789).len());
    }

    /// 测试帧头 CRC 与 body 一致
    #[test]
    fn test_crc_field_matches_body() {
        let rec = LogRecord::Begin { txn_id: 1 };
        let frame = rec.serialize(21);
        let stored_crc = u32::from_le_bytes(frame[CRC_FIELD_OFFSET..CRC_FIELD_OFFSET + 4].try_into().unwrap());
        let body = &frame[FRAME_HEADER_SIZE..];
        assert_eq!(stored_crc, crc32(body));
    }

    /// 测试三个取值方法
    #[test]
    fn test_lifecycle_accessors() {
        let begin = LogRecord::Begin { txn_id: 3 };
        assert_eq!(begin.txn_id(), Some(3));
        assert_eq!(begin.page_id(), None);

        let upd = LogRecord::Update {
            txn_id: 3, prev_lsn: 8, page_id: 1, offset: 0,
            before: vec![0], after: vec![1],
        };
        assert_eq!(upd.page_id(), Some(1));
        assert_eq!(upd.prev_lsn(), 8);
    }
}
