use crate::recovery::log_manager::LogManager;
use crate::recovery::log_record::{LogRecord, TxnId};
use crate::recovery::lsn::{Lsn, INVALID_LSN};
use std::collections::HashMap;

use crate::storage::buffer_pool::BufferPool;
use crate::storage::page::Page;
use crate::storage::page_header::PageHeader;
use crate::types::PageId;
use std::sync::Arc;
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TxnStats {
    pub is_winner: bool,
    pub last_lsn: Lsn,
}

pub type TxnTable = HashMap<TxnId, TxnStats>;
/// 分析重放撤销三阶段恢复
pub fn restore(
    log_path: &str,
    buffer_pool: &Arc<BufferPool>,
    log: &Arc<LogManager>,
) -> std::io::Result<()> {
    let records = LogManager::read_all(log_path)?;
    let txn_table = analyze(&records);

    redo(&records, buffer_pool)?;

    undo(&txn_table, &records, buffer_pool, log)?;

    Ok(())
}
/// 从日志建事务表
pub fn analyze(records: &[(Lsn, LogRecord)]) -> TxnTable {
    let mut table: TxnTable = HashMap::new();
    for (lsn, rec) in records {
        match rec {
            LogRecord::Begin { txn_id } => {
                table.insert(*txn_id, TxnStats { is_winner: false, last_lsn: *lsn });
            },
            LogRecord::Commit { txn_id }=>{
                table.get_mut(txn_id).map(|stats| { stats.is_winner = true; stats.last_lsn = *lsn; });
            }
            LogRecord::Abort { txn_id }=>{
                table.get_mut(txn_id).map(|stats| { stats.last_lsn = *lsn; });

            }
            LogRecord::Update { txn_id, .. }=>{
                table.get_mut(txn_id).map(|stats| { stats.last_lsn = *lsn; });
            }

            _ => {}
        }
    }
    table
}

/// 把 before 写回页
pub fn apply_undo_to_page(
    page: &mut Page,
    rec_lsn: Lsn,
    _page_id: PageId,
    offset: u16,
    before: &[u8],
) {

    page.write_data(offset as usize, before);
    PageHeader::write_page_lsn(page,rec_lsn);
}
/// 按 pageLSN 幂等重放 after
pub fn apply_update_to_page(
    page: &mut Page,
    rec_lsn: Lsn,
    _page_id: PageId,
    offset: u16,
    after: &[u8],
) {

    if PageHeader::read_page_lsn(page) >= rec_lsn { return; }

    page.write_data(offset as usize, after);

    PageHeader::write_page_lsn(page, rec_lsn);
}
/// 重放所有已记录的更新
pub fn redo(records: &[(Lsn, LogRecord)], buffer_pool: &Arc<BufferPool>) -> std::io::Result<()> {
    for (lsn, rec) in records {
        if let LogRecord::Update { page_id, offset, after, .. } = rec {
            let page_ref = buffer_pool.fetch_page(*page_id)?;
            let mut page = page_ref.write().unwrap();
            apply_update_to_page(&mut page, *lsn, *page_id, *offset, after);
        }

    }
    Ok(())
}
/// 沿链回滚所有输家事务
pub fn undo(
    txn_table: &TxnTable,
    records: &[(Lsn, LogRecord)],
    buffer_pool: &Arc<BufferPool>,
    log: &Arc<LogManager>,
) -> std::io::Result<()> {
    let by_lsn: HashMap<Lsn, &LogRecord> = records.iter().map(|(l, r)| (*l, r)).collect();

    for (txn_id, stats) in txn_table {
        if stats.is_winner { continue; }

        let mut next_undo: Lsn = stats.last_lsn;

        while next_undo != INVALID_LSN {
            let rec = match by_lsn.get(&next_undo) {
                Some(r) => *r,
                None => break,
            };
            match rec {
                LogRecord::Update { page_id, offset, before, prev_lsn, txn_id: rec_txn, .. } => {
                    if rec_txn != txn_id { break; }
                    let clr = LogRecord::Compensate {
                        txn_id: *txn_id,
                        prev_lsn: next_undo,
                        page_id: *page_id,
                        offset: *offset,
                        before: before.clone(),
                        undo_next_lsn: *prev_lsn,
                    };
                    let clr_lsn = log.append(&clr);
                    log.flush_to(clr_lsn).expect("flush CLR failed");
                    let page_ref = buffer_pool.fetch_page(*page_id)?;
                    let mut page = page_ref.write().unwrap();
                    apply_undo_to_page(&mut page, next_undo, *page_id, *offset, before);
                    next_undo = *prev_lsn;
                },
                LogRecord::Begin { .. } => break,
                _ => break,
            }

        }
    }
    Ok(())
}
/// 回滚单个事务
pub fn undo_txn(
    txn_id: TxnId,
    start_lsn: Lsn,
    buffer_pool: &Arc<BufferPool>,
    log: &Arc<LogManager>,
    log_path: &str,
) -> std::io::Result<()> {
    log.flush()?;
    let records = LogManager::read_all(log_path)?;
    let by_lsn: HashMap<Lsn, &LogRecord> = records.iter().map(|(l, r)| (*l, r)).collect();

    let mut next_undo: Lsn = start_lsn;

    while next_undo != INVALID_LSN {
        let rec = match by_lsn.get(&next_undo) {
            Some(r) => *r,
            None => break,
        };
        match rec {
            LogRecord::Update { page_id, offset, before, prev_lsn, txn_id: rec_txn, .. } => {
                if *rec_txn != txn_id { break; }

                let clr = LogRecord::Compensate {
                    txn_id,
                    prev_lsn: next_undo,
                    page_id: *page_id,
                    offset: *offset,
                    before: before.clone(),
                    undo_next_lsn: *prev_lsn,
                };
                let clr_lsn = log.append(&clr);
                log.flush_to(clr_lsn).expect("flush CLR failed");

                let page_ref = buffer_pool.fetch_page(*page_id)?;
                let mut page = page_ref.write().unwrap();
                apply_undo_to_page(&mut page, clr_lsn, *page_id, *offset, before);

                next_undo = *prev_lsn;
            }
            LogRecord::Begin { .. } => break,
            LogRecord::Abort { .. } => break,
            _ => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试赢家与输家判定
    #[test]
    fn test_analysis_winners_and_losers() {
        let recs = vec![
            (10, LogRecord::Begin { txn_id: 1 }),
            (11, LogRecord::Commit { txn_id: 1 }),
            (12, LogRecord::Begin { txn_id: 2 }),
            (13, LogRecord::Begin { txn_id: 3 }),
            (14, LogRecord::Abort { txn_id: 3 }),
        ];
        let t = analyze(&recs);
        assert_eq!(t.get(&1), Some(&TxnStats { is_winner: true, last_lsn: 11 }));
        assert_eq!(t.get(&2), Some(&TxnStats { is_winner: false, last_lsn: 12 }));
        assert_eq!(t.get(&3), Some(&TxnStats { is_winner: false, last_lsn: 14 }));
    }

    /// 测试更新只推进最后 LSN
    #[test]
    fn test_analysis_update_advances_last_lsn_only() {
        let recs = vec![
            (20, LogRecord::Begin { txn_id: 1 }),
            (21, LogRecord::Update { txn_id: 1, prev_lsn: 20, page_id: 7, offset: 0, before: vec![0], after: vec![1] }),
            (22, LogRecord::Update { txn_id: 1, prev_lsn: 21, page_id: 7, offset: 4, before: vec![0; 4], after: vec![1; 4] }),
        ];
        let t = analyze(&recs);
        assert_eq!(t.get(&1), Some(&TxnStats { is_winner: false, last_lsn: 22 }));
    }

    /// 测试重放写入 after
    #[test]
    fn test_apply_update_writes_after_image() {
        let mut page = Page::new(42);
        page.write_data(100, &[0xAA, 0xAA, 0xAA]);
        PageHeader::write_page_lsn(&mut page, INVALID_LSN);
        apply_update_to_page(&mut page, 100, 42, 100, &[0x11, 0x22, 0x33]);
        assert_eq!(page.read_data(100, 3), &[0x11, 0x22, 0x33]);
        assert_eq!(PageHeader::read_page_lsn(&page), 100);
    }

    /// 测试重放是幂等的
    #[test]
    fn test_apply_update_is_idempotent() {
        let mut page = Page::new(42);
        PageHeader::write_page_lsn(&mut page, 200);
        let snapshot = page.read_data(100, 3).to_vec();
        apply_update_to_page(&mut page, 100, 42, 100, &[0x99, 0x99, 0x99]);
        assert_eq!(page.read_data(100, 3), &snapshot[..]);
        assert_eq!(PageHeader::read_page_lsn(&page), 200);
    }

    /// 测试撤销写入 before
    #[test]
    fn test_apply_undo_writes_before_image() {
        let mut page = Page::new(42);
        page.write_data(100, &[0x11, 0x22, 0x33]);
        PageHeader::write_page_lsn(&mut page, 50);
        apply_undo_to_page(&mut page, 50, 42, 100, &[0xAA, 0xAA, 0xAA]);
        assert_eq!(page.read_data(100, 3), &[0xAA, 0xAA, 0xAA]);
        assert_eq!(PageHeader::read_page_lsn(&page), 50);
    }

    /// 测试端到端崩溃恢复
    #[test]
    fn test_end_to_end_crash_recovery() {
        use std::fs::{self, OpenOptions};
        use crate::storage::disk_manager::DiskManager;

        let db_path = "./data/test_restore.db";
        let log_path = "./data/test_restore.log";
        let _ = fs::remove_file(db_path);
        let _ = fs::remove_file(log_path);
        fs::create_dir_all("./data").unwrap();

        {
            let file = OpenOptions::new().read(true).write(true).create(true)
                .open(db_path).unwrap();
            let mut dm = DiskManager::from_file(file);
            let mut page = Page::new(5);
            page.write_data(100, &[0xAA; 10]);
            dm.write_page(5, &page.data).unwrap();
        }

        {
            let lm = LogManager::from_path(log_path).unwrap();
            let l1 = lm.append(&LogRecord::Begin { txn_id: 1 });
            let _l2 = lm.append(&LogRecord::Update {
                txn_id: 1, prev_lsn: l1, page_id: 5, offset: 100,
                before: vec![0xAA; 10], after: vec![0x11; 10],
            });
            let l3 = lm.append(&LogRecord::Commit { txn_id: 1 });
            lm.flush_to(l3).unwrap();

            let l4 = lm.append(&LogRecord::Begin { txn_id: 2 });
            let l5 = lm.append(&LogRecord::Update {
                txn_id: 2, prev_lsn: l4, page_id: 5, offset: 110,
                before: vec![0x00; 10], after: vec![0x22; 10],
            });
            lm.flush_to(l5).unwrap();
        }

        let file = OpenOptions::new().read(true).write(true).create(true)
            .open(db_path).unwrap();
        let dm = DiskManager::from_file(file);
        let lm = Arc::new(LogManager::from_path(log_path).unwrap());
        let bp = Arc::new(BufferPool::new(dm, Arc::clone(&lm)));

        restore(log_path, &bp, &lm).unwrap();

        let page_ref = bp.fetch_page(5).unwrap();
        let page = page_ref.read().unwrap();
        assert_eq!(page.read_data(100, 10), &[0x11; 10][..], "赢家数据应存活");
        assert_eq!(page.read_data(110, 10), &[0x00; 10][..], "输家数据应被撤销");

        drop(page);
        drop(page_ref);
        let _ = fs::remove_file(db_path);
        let _ = fs::remove_file(log_path);
    }
}
