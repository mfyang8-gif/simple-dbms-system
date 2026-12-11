use crate::config::PAGE_SIZE;
use crate::record::Record;

use crate::recovery::log_manager::LogManager;
use crate::recovery::log_record::{LogRecord, TxnId};
use crate::recovery::lsn::{Lsn, INVALID_LSN};
use crate::storage::page::Page;
use crate::storage::page_header::{
    PageHeader, DATA_START, LOGGED_HEADER_SIZE, PAGE_HEADER_SIZE, SLOT_ENTRY_SIZE,
};
use crate::types::{PageId, SlotId};
use std::sync::Arc;

pub struct WalContext {
    log: Arc<LogManager>,
    txn_id: TxnId,
    last_lsn: Lsn,
}

impl WalContext {
    /// 用事务号和 Begin 的 LSN 建游标
    pub fn with_txn(log: Arc<LogManager>, txn_id: TxnId, begin_lsn: Lsn) -> WalContext {
        Self { log, txn_id, last_lsn: begin_lsn }
    }

    /// 返回已写最后一条日志的 LSN
    pub fn last_lsn(&self) -> Lsn {
        self.last_lsn
    }

    /// 记一条页内字节改写日志
    pub(crate) fn log_write(&mut self, page_id: PageId, offset: usize, before: Vec<u8>, after: &[u8]) -> Lsn {
        debug_assert_eq!(before.len(), after.len(), "物理日志要求 before/after 等长");
        let rec = LogRecord::Update {
            txn_id: self.txn_id,
            prev_lsn: self.last_lsn,
            page_id,
            offset: offset as u16,
            before,
            after: after.to_vec(),
        };
        let lsn = self.log.append(&rec);
        self.last_lsn = lsn;
        lsn
    }
}
/// 先记日志再写页
fn logged_write(page: &mut Page, wal: &mut WalContext, offset: usize, buf: &[u8]) {
    let before = page.read_data(offset, buf.len()).to_vec();
    wal.log_write(page.id, offset, before, buf);
    page.write_data(offset, buf);
}

/// 算槽条目在页内的偏移
fn slot_offset_in_page(slot: usize) -> usize {
    PAGE_HEADER_SIZE + slot * SLOT_ENTRY_SIZE
}

/// 读槽的偏移与长度
fn read_slot(page: &Page, slot: usize) -> (u16, u16) {
    let off = slot_offset_in_page(slot);
    let buf = page.read_data(off, SLOT_ENTRY_SIZE);
    let offset = u16::from_le_bytes(buf[0..2].try_into().unwrap());
    let length = u16::from_le_bytes(buf[2..4].try_into().unwrap());
    (offset, length)
}
/// 找一个墓碑槽来复用
fn find_reusable_slot(page: &Page, slot_count: usize) -> Option<usize> {
    for s in 0..slot_count {
        let (offset, _) = read_slot(page, s);
        if offset == 0 {
            return Some(s);
        }
    }
    None
}

/// 拼出 4 字节槽条目
fn slot_bytes(offset: u16, length: u16) -> [u8; SLOT_ENTRY_SIZE] {
    let mut buf = [0u8; SLOT_ENTRY_SIZE];
    buf[0..2].copy_from_slice(&offset.to_le_bytes());
    buf[2..4].copy_from_slice(&length.to_le_bytes());
    buf
}

/// 直接写槽，不记日志
fn write_slot(page: &mut Page, slot: usize, offset: u16, length: u16) {
    let off = slot_offset_in_page(slot);
    page.write_data(off, &slot_bytes(offset, length));
}

/// 插一条记录，空间不够先压缩
pub fn insert_record(page: &mut Page, record: &Record, wal: &mut WalContext) -> Option<SlotId> {
    let mut header = PageHeader::read_from_page(page);
    let record_data = record.data();
    let record_len = record_data.len() as u16;
    let needed = SLOT_ENTRY_SIZE as u16 + record_len;

    if header.free_space() < needed {
        if header.has_tombstones() {
            compact(page, wal);
            header = PageHeader::read_from_page(page);
        }
        if header.free_space() < needed {
            if wal.last_lsn() != INVALID_LSN {
                PageHeader::write_page_lsn(page, wal.last_lsn());
            }
            return None;
        }
    }

    let data_offset = header.free_space_start - record_len;
    logged_write(page, wal, data_offset as usize, record_data);

    let append_id = header.slot_count as usize;
    let slot_id = find_reusable_slot(page, append_id).unwrap_or(append_id);
    let is_reuse = slot_id < append_id;
    logged_write(page, wal, slot_offset_in_page(slot_id), &slot_bytes(data_offset, record_len));

    if !is_reuse {
        header.slot_count += 1;
        header.free_space_end += SLOT_ENTRY_SIZE as u16;
    }
    header.free_space_start = data_offset;
    header.increment_occupied();
    let hb = header.to_bytes();
    logged_write(page, wal, 0, &hb[..LOGGED_HEADER_SIZE]);

    PageHeader::write_page_lsn(page, wal.last_lsn());

    Some(slot_id as SlotId)
}
/// 读指定槽位的记录
pub fn read_record(page: &Page, slot: SlotId) -> std::io::Result<Record> {
    let header = PageHeader::read_from_page(page);
    let slot = slot as usize;
    if slot >= header.slot_count as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Slot {} out of range [0..{})", slot, header.slot_count),
        ));
    }

    let (offset, length) = read_slot(page, slot);
    if offset == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Slot {} is a tombstone (deleted)", slot),
        ));
    }

    let data = page.read_data(offset as usize, length as usize).to_vec();
    Record::new(data)
}

/// 删指定槽位的记录打墓碑
pub fn delete_record(page: &mut Page, slot: SlotId, wal: &mut WalContext) -> std::io::Result<()> {
    let mut header = PageHeader::read_from_page(page);
    let slot = slot as usize;
    if slot >= header.slot_count as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Slot {} out of range [0..{})", slot, header.slot_count),
        ));
    }

    let (offset, _) = read_slot(page, slot);
    if offset == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Slot {} is already deleted", slot),
        ));
    }

    logged_write(page, wal, slot_offset_in_page(slot), &slot_bytes(0, 0));

    header.decrement_occupied();
    let hb = header.to_bytes();
    logged_write(page, wal, 0, &hb[..LOGGED_HEADER_SIZE]);

    PageHeader::write_page_lsn(page, wal.last_lsn());

    Ok(())
}

/// 原地改写，变长则返回 false
pub fn update_record(
    page: &mut Page,
    slot: SlotId,
    record: &Record,
    wal: &mut WalContext,
) -> std::io::Result<bool> {
    let header = PageHeader::read_from_page(page);
    let slot = slot as usize;
    if slot >= header.slot_count as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Slot {} out of range [0..{})", slot, header.slot_count),
        ));
    }

    let (offset, old_len) = read_slot(page, slot);
    if offset == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Slot {} is a tombstone (deleted)", slot),
        ));
    }

    let data = record.data();
    let new_len = data.len() as u16;
    if new_len > old_len {
        return Ok(false);
    }

    logged_write(page, wal, offset as usize, data);

    if new_len != old_len {
        logged_write(page, wal, slot_offset_in_page(slot), &slot_bytes(offset, new_len));
    }

    PageHeader::write_page_lsn(page, wal.last_lsn());

    Ok(true)
}

/// 扫出页内所有存活记录
pub fn scan_page(page: &Page) -> Vec<(SlotId, Record)> {
    let header = PageHeader::read_from_page(page);
    let mut records = Vec::new();

    for slot in 0..header.slot_count as usize {
        let (offset, length) = read_slot(page, slot);
        if offset == 0 {
            continue;
        }
        let data = page.read_data(offset as usize, length as usize).to_vec();
        if let Ok(record) = Record::new(data) {
            records.push((slot as SlotId, record));
        }
    }

    records
}

/// 压缩页内碎片
fn compact(page: &mut Page, wal: &mut WalContext) {
    let header = PageHeader::read_from_page(page);

    let body_off = PAGE_HEADER_SIZE;
    let body_len = PAGE_SIZE - PAGE_HEADER_SIZE;
    let body_before = page.read_data(body_off, body_len).to_vec();

    let mut live_slots: Vec<(usize, Vec<u8>)> = Vec::new();
    for slot in 0..header.slot_count as usize {
        let (offset, length) = read_slot(page, slot);
        if offset > 0 {
            let data = page.read_data(offset as usize, length as usize).to_vec();
            live_slots.push((slot, data));
        }
    }

    let mut new_free_start = DATA_START;
    for item in &live_slots {
        let data = &item.1;
        new_free_start -= data.len() as u16;
        page.write_data(new_free_start as usize, data);
    }

    let new_free_end = PAGE_HEADER_SIZE as u16 + header.slot_count as u16 * SLOT_ENTRY_SIZE as u16;

    for (i, item) in live_slots.iter().enumerate() {
        let data = &item.1;
        let mut cumulative = new_free_start;
        for j in 0..=i {
            cumulative += live_slots[j].1.len() as u16;
        }
        let this_offset = cumulative - data.len() as u16;
        write_slot(page, i, this_offset, data.len() as u16);
    }

    let body_after = page.read_data(body_off, body_len);
    wal.log_write(page.id, body_off, body_before, body_after);

    let mut new_header = PageHeader::read_from_page(page);
    new_header.free_space_start = new_free_start;
    new_header.free_space_end = new_free_end;
    new_header.occupied_count = live_slots.len() as u16;
    let hb = new_header.to_bytes();
    logged_write(page, wal, 0, &hb[..LOGGED_HEADER_SIZE]);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个空白测试页
    fn make_test_page() -> Page {
        let mut page = Page::new(1);
        let header = PageHeader::new();
        header.write_to_page(&mut page);
        page.is_dirty = false;
        page
    }

    /// 建带独立日志的 WAL 上下文
    fn test_wal(tag: &str) -> WalContext {
        let _ = std::fs::create_dir_all("./data");
        let path = format!("./data/test_page_ops_{}.log", tag);
        let _ = std::fs::remove_file(&path);
        let lm = Arc::new(LogManager::from_path(&path).unwrap());
        WalContext::with_txn(lm, 1, INVALID_LSN)
    }

    /// 测试插入后能读回
    #[test]
    fn test_insert_and_read() {
        let mut page = make_test_page();
        let mut wal = test_wal("insert_and_read");
        let record = Record::new(b"Hello, World!".to_vec()).unwrap();

        let slot = insert_record(&mut page, &record, &mut wal).unwrap();
        assert_eq!(slot, 0);

        let restored = read_record(&page, slot).unwrap();
        assert_eq!(restored.data(), record.data());
    }

    /// 测试插入会写日志并点亮 pageLSN
    #[test]
    fn test_insert_writes_update_log_and_page_lsn() {
        let mut page = make_test_page();
        let mut wal = test_wal("logged_insert");
        assert_eq!(PageHeader::read_page_lsn(&page), INVALID_LSN);

        let rec = Record::new(b"logged!".to_vec()).unwrap();
        let _slot = insert_record(&mut page, &rec, &mut wal).unwrap();

        assert!(wal.last_lsn() > INVALID_LSN, "insert 必须 append Update 日志");
        assert_eq!(PageHeader::read_page_lsn(&page), wal.last_lsn());
    }

    /// 测试连续插入直到放不下
    #[test]
    fn test_insert_multiple() {
        let mut page = make_test_page();
        let mut wal = test_wal("insert_multiple");

        let mut count = 0u32;
        loop {
            let data = format!("record-{}", count).into_bytes();
            let record = Record::new(data).unwrap();
            if insert_record(&mut page, &record, &mut wal).is_none() {
                break;
            }
            count += 1;
        }

        let header = PageHeader::read_from_page(&page);
        assert_eq!(header.occupied_count as u32, count);
        assert!(count > 100, "should fit over 100 small records, got {}", count);
    }

    /// 测试删除后槽位可复用
    #[test]
    fn test_delete_and_reinsert() {
        let mut page = make_test_page();
        let mut wal = test_wal("delete_and_reinsert");

        let r1 = Record::new(b"first".to_vec()).unwrap();
        let r2 = Record::new(b"second".to_vec()).unwrap();
        let s1 = insert_record(&mut page, &r1, &mut wal).unwrap();
        let _s2 = insert_record(&mut page, &r2, &mut wal).unwrap();

        delete_record(&mut page, s1, &mut wal).unwrap();
        assert!(read_record(&page, s1).is_err());

        let header = PageHeader::read_from_page(&page);
        assert_eq!(header.occupied_count, 1);

        let r3 = Record::new(b"third".to_vec()).unwrap();
        let s3 = insert_record(&mut page, &r3, &mut wal).unwrap();
        assert_eq!(s3, s1);

        let restored = read_record(&page, s3).unwrap();
        assert_eq!(restored.data(), r3.data());
    }

    /// 测试扫描返回全部存活记录
    #[test]
    fn test_scan_page() {
        let mut page = make_test_page();
        let mut wal = test_wal("scan_page");

        let r1 = Record::new(b"aaa".to_vec()).unwrap();
        let r2 = Record::new(b"bbb".to_vec()).unwrap();
        let r3 = Record::new(b"ccc".to_vec()).unwrap();
        insert_record(&mut page, &r1, &mut wal).unwrap();
        insert_record(&mut page, &r2, &mut wal).unwrap();
        insert_record(&mut page, &r3, &mut wal).unwrap();

        let results = scan_page(&page);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0, 0);
        assert_eq!(results[0].1.data(), b"aaa");
        assert_eq!(results[1].0, 1);
        assert_eq!(results[1].1.data(), b"bbb");
        assert_eq!(results[2].0, 2);
        assert_eq!(results[2].1.data(), b"ccc");
    }

    /// 测试删不存在的槽会报错
    #[test]
    fn test_delete_nonexistent_slot() {
        let mut page = make_test_page();
        let mut wal = test_wal("delete_nonexistent");
        assert!(delete_record(&mut page, 3, &mut wal).is_err());
    }

    /// 测试读空槽会报错
    #[test]
    fn test_read_empty_slot() {
        let page = make_test_page();
        assert!(read_record(&page, 0).is_err());
    }

    /// 测试压缩能回收空间
    #[test]
    fn test_compaction_reclaims_space() {
        let mut page = make_test_page();
        let mut wal = test_wal("compaction");

        let s0 = insert_record(&mut page, &Record::new(b"AAAA".to_vec()).unwrap(), &mut wal).unwrap();
        let s1 = insert_record(&mut page, &Record::new(b"BBBB".to_vec()).unwrap(), &mut wal).unwrap();
        let _s2 = insert_record(&mut page, &Record::new(b"CCCC".to_vec()).unwrap(), &mut wal).unwrap();

        let header_before = PageHeader::read_from_page(&page);
        let free_before = header_before.free_space();

        delete_record(&mut page, s0, &mut wal).unwrap();
        delete_record(&mut page, s1, &mut wal).unwrap();

        let big_data = vec![0xAB; 100];
        let big_record = Record::new(big_data.clone()).unwrap();
        let s3 = insert_record(&mut page, &big_record, &mut wal);
        assert!(s3.is_some(), "compaction should reclaim enough space");

        let header_after = PageHeader::read_from_page(&page);
        assert!(header_after.free_space() > free_before - 110);
        assert_eq!(header_after.occupied_count, 2);

        let results = scan_page(&page);
        assert_eq!(results.len(), 2);
    }
}
