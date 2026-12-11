use std::collections::HashMap;
use std::sync::Arc;

use crate::recovery::log_manager::LogManager;
use crate::recovery::log_record::{LogRecord, TxnId};

use crate::recovery::lsn::{Lsn, INVALID_LSN};
use crate::types::PageId;
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TxnStatus { Active, Committed, Aborted }

pub struct Transaction {
    pub txn_id: TxnId,
    pub status: TxnStatus,
    pub last_lsn: Lsn,
}

pub struct TransactionManager {
    next_txn_id: TxnId,
    active: HashMap<TxnId, Transaction>,
    log: Arc<LogManager>,
}

impl TransactionManager {
    /// 建事务管理器
    pub fn new(log: Arc<LogManager>) -> Self {
        Self { next_txn_id: 1, active: HashMap::new(), log }
    }

    /// 开事务并写 Begin 日志
    pub fn begin(&mut self) -> (TxnId, Lsn) {
        let txn_id = self.next_txn_id;
        self.next_txn_id += 1;
        let lsn = self.log.append(&LogRecord::Begin { txn_id });
        self.active.insert(txn_id, Transaction { txn_id, status: TxnStatus::Active, last_lsn: lsn });
        (txn_id, lsn)
    }

    /// 写 Abort 并摘出活跃表
    pub fn abort(&mut self, txn_id: TxnId) {
        self.log.append(&LogRecord::Abort { txn_id });
        self.active.remove(&txn_id);
    }
    /// 记一条更新并推进链
    pub fn log_update(
        &mut self,
        txn_id: TxnId,
        page_id: PageId,
        offset: u16,
        before: Vec<u8>,
        after: Vec<u8>,
    ) -> Lsn {

        let prev_lsn =self.active.get(&txn_id).map(|t| t.last_lsn).unwrap_or(INVALID_LSN);

        let lsn = self.log.append(&LogRecord::Update { txn_id, prev_lsn, page_id, offset, before, after });
        self.active.get_mut(&txn_id).unwrap().last_lsn = lsn;
        lsn
    }
    /// 写 Commit 刷盘后摘除
    pub fn commit(&mut self, txn_id: TxnId) {
       let lsn= self.log.append(&LogRecord::Commit { txn_id: txn_id });
        self.log.flush_to(lsn).expect("flush commit log failed");
        self.active.remove(&txn_id);

    }

    /// 查事务最后一条日志的 LSN
    pub fn last_lsn(&self, txn_id: TxnId) -> Lsn {
        self.active.get(&txn_id).map(|t| t.last_lsn).unwrap_or(INVALID_LSN)
    }

    /// 语句结束后回写游标
    pub fn set_last_lsn(&mut self, txn_id: TxnId, lsn: Lsn) {
        if let Some(t) = self.active.get_mut(&txn_id) {
            t.last_lsn = lsn;
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::log_manager::LogManager;
    use std::sync::Arc;

    /// 测试事务四段日志成链
    #[test]
    fn test_full_txn_lifecycle_chain() {
        std::fs::create_dir_all("./data").unwrap();
        let path = "./data/test_txn_lifecycle.log";
        let _ = std::fs::remove_file(path);

        let log = Arc::new(LogManager::from_path(path).unwrap());
        let mut tm = TransactionManager::new(log.clone());

        let (txn_id, _begin_lsn) = tm.begin();
        tm.log_update(txn_id, 7, 16, vec![0, 0, 0], vec![1, 2, 3]);
        tm.log_update(txn_id, 7, 24, vec![0, 0], vec![9, 8]);
        tm.commit(txn_id);

        let records = LogManager::read_all(path).unwrap();

        assert_eq!(records.len(), 4, "应有 Begin/Update/Update/Commit 四条");

        assert!(matches!(&records[0].1, LogRecord::Begin { .. }), "第0条应为 Begin");
        assert!(matches!(&records[1].1, LogRecord::Update { .. }), "第1条应为 Update");
        assert!(matches!(&records[2].1, LogRecord::Update { .. }), "第2条应为 Update");
        assert!(matches!(&records[3].1, LogRecord::Commit { .. }), "第3条应为 Commit");

        for (_, rec) in &records {
            assert_eq!(rec.txn_id(), Some(txn_id), "所有记录 txn_id 应一致");
        }

        if let LogRecord::Update { prev_lsn, .. } = &records[1].1 {
            assert_eq!(*prev_lsn, records[0].0, "第1条 Update.prev_lsn 应 = Begin 的 lsn");
        } else {
            panic!("records[1] 不是 Update");
        }
        if let LogRecord::Update { prev_lsn, .. } = &records[2].1 {
            assert_eq!(*prev_lsn, records[1].0, "第2条 Update.prev_lsn 应 = 第1条 Update 的 lsn");
        } else {
            panic!("records[2] 不是 Update");
        }
    }}
