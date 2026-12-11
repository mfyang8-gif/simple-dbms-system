use std::sync::{Arc, Mutex};

use crate::catalog::{Catalog, TableMeta};
use crate::config::PAGE_SIZE;
use crate::recovery::log_manager::LogManager;
use crate::recovery::transaction::TransactionManager;
use crate::storage::buffer_pool::BufferPool;
use crate::storage::disk_manager::DiskManager;
use crate::storage::file_header::FileHeader;
use crate::storage::free_page_manager::FreePageManager;
use crate::table::{Column, Table};
use std::collections::HashMap;
use std::path::PathBuf;

const MAX_PAGES: u32 = 1024;

const RESERVED_PAGES: u32 = 3;

pub struct Database {
    buffer_pool: Arc<BufferPool>,
    catalog: Catalog,
    free_mgr: FreePageManager,
    file_header: FileHeader,
    log_manager: Arc<LogManager>,
    txn_mgr: Arc<Mutex<TransactionManager>>,
    log_path: String,
    db_path: String,
}

impl Database {
    /// 用默认路径打开数据库
    pub fn open() -> std::io::Result<Self> {
        Self::open_at(crate::config::DB_FILE, crate::config::LOG_FILE)
    }

    /// 用指定路径打开数据库-有则打开，无则创建初始化
    pub fn open_at(db_path: &str, log_path: &str) -> std::io::Result<Self> {
        let disk_manager = DiskManager::open_at(db_path)?;
        let is_new = disk_manager.is_empty()?;
        let log_manager = Arc::new(LogManager::from_path(log_path)?);

        if is_new {
            let mut dm = disk_manager;
            dm.preallocate(RESERVED_PAGES)?;
            let bp = Arc::new(BufferPool::new(dm, log_manager.clone()));
            Self::init_new(bp, log_manager, db_path, log_path)
        } else {
            let bp = Arc::new(BufferPool::new(disk_manager, log_manager.clone()));
            Self::load_existing(bp, log_manager, db_path, log_path)
        }
    }

    /// 插入一行并返回行号
    pub fn insert(&mut self, table: &mut Table, row: crate::row::Row) -> std::io::Result<crate::types::RowId> {
        self.insert_in_txn(table, row, None)
    }

    /// 在事务内插入一行
    pub fn insert_in_txn(&mut self, table: &mut Table, row: crate::row::Row, txn: Option<crate::recovery::log_record::TxnId>) -> std::io::Result<crate::types::RowId> {
        table.insert_row(row, &mut self.free_mgr, &mut self.catalog, &self.txn_mgr, txn)
    }
    /// 初始化新建库的文件与目录
    fn init_new(buffer_pool: Arc<BufferPool>, log_manager: Arc<LogManager>, db_path: &str, log_path: &str) -> std::io::Result<Self> {
        let txn_mgr = Arc::new(Mutex::new(TransactionManager::new(log_manager.clone())));

        let file_header = FileHeader::new();
        {
            let page0 = buffer_pool.fetch_page(0)?;
            let mut p = page0.write().unwrap();
            file_header.write_to_page(&mut p);
        }

        let mut free_mgr = FreePageManager::new(PAGE_SIZE as u64, MAX_PAGES);
        free_mgr.mark_used(0);
        free_mgr.mark_used(1);
        free_mgr.mark_used(2);
        let catalog = Catalog::new(buffer_pool.clone());

        buffer_pool.flush()?;

        Ok(Self { buffer_pool, catalog, free_mgr, file_header, log_manager, txn_mgr, log_path: log_path.to_string(), db_path: db_path.to_string() })
    }

    /// 加载已有库并重放日志
    fn load_existing(buffer_pool: Arc<BufferPool>, log_manager: Arc<LogManager>, db_path: &str, log_path: &str) -> std::io::Result<Self> {
        let txn_mgr = Arc::new(Mutex::new(TransactionManager::new(log_manager.clone())));
        let page0 = buffer_pool.fetch_page(0)?;
        let file_header = FileHeader::read_from_page(&page0.read().unwrap())?;

        let mut free_mgr = FreePageManager::new(PAGE_SIZE as u64, MAX_PAGES);

        crate::recovery::restore::restore(log_path, &buffer_pool, &log_manager)?;

        let catalog = Catalog::load(buffer_pool.clone())?;

        catalog.rebuild_free_bitmap(&mut free_mgr);
        free_mgr.flush(&buffer_pool)?;

        Ok(Self { buffer_pool, catalog, free_mgr, file_header, log_manager, txn_mgr, log_path: log_path.to_string(), db_path: db_path.to_string() })
    }

    /// 建表并写入目录
    pub fn create_table(&mut self, name: &str, columns: Vec<Column>, checks: Vec<crate::sql::ast::Expr>) -> std::io::Result<Table> {
        let table = self.catalog.create_table(
            name.to_string(),
            columns,
            checks,
            &mut self.free_mgr,
        )?;
        self.sync_file_header()?;
        Ok(table)
    }

    /// 删表并回收页
    pub fn drop_table(&mut self, name: &str) -> std::io::Result<()> {
        self.catalog.drop_table(name, &mut self.free_mgr)?;
        self.sync_file_header()?;
        Ok(())
    }

    /// 改写表的列定义
    pub fn alter_columns(&mut self, name: &str, columns: &[Column]) -> std::io::Result<()> {
        self.catalog.update_columns(name, columns, &mut self.free_mgr)?;
        self.sync_file_header()?;
        Ok(())
    }

    /// 按名字取出表
    pub fn open_table(&self, name: &str) -> std::io::Result<Table> {
        self.catalog.open_table(name)
    }

    /// 列出所有表名
    pub fn list_tables(&self) -> Vec<&str> {
        self.catalog.list_tables()
    }

    /// 取表的元信息
    pub fn get_table_meta(&self, name: &str) -> Option<&TableMeta> {
        self.catalog.get_table_meta(name)
    }

    /// 把目录写回文件头
    fn sync_file_header(&mut self) -> std::io::Result<()> {
        self.file_header.page_count = self.free_mgr.total_pages() as u32;
        self.file_header.free_page_count = self.free_mgr.count_free_pages();

        let page0 = self.buffer_pool.fetch_page(0)?;
        let mut p = page0.write().unwrap();
        self.file_header.write_to_page(&mut p);
        Ok(())
    }

    /// 刷盘并关闭
    pub fn shutdown(&mut self) -> std::io::Result<()> {
        self.catalog.flush(&mut self.free_mgr)?;
        self.free_mgr.flush(&self.buffer_pool)?;
        self.sync_file_header()?;
        self.buffer_pool.flush()?;
        self.log_manager.flush()?;
        Ok(())
    }

    /// 取缓冲池引用
    pub fn buffer_pool(&self) -> &Arc<BufferPool> { &self.buffer_pool }
    /// 取日志管理器引用
    pub fn log_manager(&self) -> &Arc<LogManager> { &self.log_manager }
    /// 取日志文件路径
    pub fn log_path(&self) -> &str { &self.log_path }
    /// 取数据文件路径
    pub fn db_path(&self) -> &str { &self.db_path }
    /// 取目录的可变引用
    pub fn catalog_mut(&mut self) -> &mut Catalog { &mut self.catalog }
    /// 取空闲页管理器的可变引用
    pub fn free_mgr_mut(&mut self) -> &mut FreePageManager { &mut self.free_mgr }
    /// 取事务管理器引用
    pub fn txn_mgr(&self) -> &Arc<Mutex<TransactionManager>> { &self.txn_mgr }

}

pub struct DbRegistry {
    root: PathBuf,
    default_name: String,
    default_db: Database,
    others: HashMap<String, Database>,
}

impl DbRegistry {
    /// 建一个库注册表
    pub fn new(default_db: Database) -> Self {
        let p = PathBuf::from(default_db.db_path());
        let root = p.parent()
            .map(|x| x.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let default_name = p.file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "main".to_string());
        Self { root, default_name, default_db, others: HashMap::new() }
    }

    /// 按名字解析出库并确保打开
    pub fn resolve(
        &mut self,
        name: Option<&str>,
    ) -> Result<(&mut Database, Option<&mut Database>), String> {
        let name = match name {
            None => return Ok((&mut self.default_db, None)),
            Some(n) => n,
        };
        if name == self.default_name {
            return Ok((&mut self.default_db, None));
        }

        self.ensure_open(name)?;

        let cur = self.others.get_mut(name)
            .ok_or_else(|| format!("database '{}' does not exist", name))?;
        Ok((cur, Some(&mut self.default_db)))
    }

    /// 确保指定库已打开
    fn ensure_open(&mut self, name: &str) -> Result<(), String> {
        if self.others.contains_key(name) {
            return Ok(());
        }
        let db_file = self.root.join(format!("{}.db", name));
        let log_file = self.root.join(format!("{}.log", name));

        if !db_file.exists() {
            return Err(format!("database '{}' does not exist", name));
        }

        let db_s = db_file.to_string_lossy().to_string();
        let log_s = log_file.to_string_lossy().to_string();
        let db = Database::open_at(&db_s, &log_s)
            .map_err(|e| format!("open database '{}': {}", name, e))?;
        self.others.insert(name.to_string(), db);
        Ok(())
    }

    /// 关闭所有已打开的库
    pub fn shutdown(&mut self) {
        for db in self.others.values_mut() {
            let _ = db.shutdown();
        }
        let _ = self.default_db.shutdown();
    }

    /// 列出数据目录下的所有库（以目录里的 *.db 文件为准，无系统表）
    pub fn list_databases(&self) -> Vec<String> {
        let mut names: Vec<String> = vec![self.default_name.clone()];
        if let Ok(entries) = std::fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("db") {
                    continue;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if stem != self.default_name && !names.iter().any(|n| n == stem) {
                        names.push(stem.to_string());
                    }
                }
            }
        }
        names.sort();
        names
    }
    /// 关闭并删除指定库
    pub fn drop_db(&mut self, name: &str) -> Result<(), String> {
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err(format!("invalid database name '{}'", name));
        }
        if name == self.default_name {
            return Err(format!("cannot drop the default database '{}'", name));
        }

        let db_file = self.root.join(format!("{}.db", name));
        let log_file = self.root.join(format!("{}.log", name));

        if !db_file.exists() && !log_file.exists() {
            return Err(format!("database '{}' does not exist", name));
        }

        if let Some(mut db) = self.others.remove(name) {
            if let Err(e) = db.shutdown() {
                self.others.insert(name.to_string(), db);
                return Err(format!("close database '{}': {}", name, e));
            }
        }

        if log_file.exists() {
            std::fs::remove_file(&log_file)
                .map_err(|e| format!("remove '{}': {}", log_file.display(), e))?;
        }
        if db_file.exists() {
            std::fs::remove_file(&db_file)
                .map_err(|e| format!("remove '{}': {}", db_file.display(), e))?;
        }
        Ok(())
    }

}
#[cfg(test)]
mod drop_db_tests {
    use super::*;

    #[test]
    fn test_registry_drop_db() {
        let main = "./data/test_reg_main";
        let hot = "./data/test_reg_hot";
        let cold = "./data/test_reg_cold";
        let paths = |b: &str| (format!("{}.db", b), format!("{}.log", b));
        for b in [main, hot, cold] {
            let (d, l) = paths(b);
            let _ = std::fs::remove_file(d);
            let _ = std::fs::remove_file(l);
        }

        let (md, ml) = paths(main);
        let db = Database::open_at(&md, &ml).unwrap();
        let mut reg = DbRegistry::new(db);

        for b in [hot, cold] {
            let (d, l) = paths(b);
            let mut t = Database::open_at(&d, &l).unwrap();
            t.shutdown().unwrap();
        }
        reg.ensure_open("test_reg_hot").unwrap();

        assert!(reg.drop_db("test_reg_main").is_err(), "默认库不能删");
        assert!(reg.drop_db("no_such_db").is_err(), "不存在的库要报错");

        for name in ["test_reg_hot", "test_reg_cold"] {
            reg.drop_db(name).unwrap();
        }
        for base in [hot, cold] {
            let (d, l) = paths(base);
            assert!(!std::path::Path::new(&d).exists(), "{} 应已删除", d);
            assert!(!std::path::Path::new(&l).exists(), "{} 应已删除", l);
        }

        reg.shutdown();
        let _ = std::fs::remove_file(md);
        let _ = std::fs::remove_file(ml);
    }

    #[test]
    fn test_registry_list_databases() {
        let main = "./data/test_lsdb_main";
        let other = "./data/test_lsdb_other";
        let paths = |b: &str| (format!("{}.db", b), format!("{}.log", b));
        for b in [main, other] {
            let (d, l) = paths(b);
            let _ = std::fs::remove_file(d);
            let _ = std::fs::remove_file(l);
        }

        let (md, ml) = paths(main);
        let db = Database::open_at(&md, &ml).unwrap();
        let mut reg = DbRegistry::new(db);

        // 造第二个库文件（只建文件，不打开）
        let (od, ol) = paths(other);
        let mut t = Database::open_at(&od, &ol).unwrap();
        t.shutdown().unwrap();

        let names = reg.list_databases();
        assert!(names.contains(&"test_lsdb_main".to_string()), "缺默认库: {:?}", names);
        assert!(names.contains(&"test_lsdb_other".to_string()), "缺第二个库: {:?}", names);
        // 只认 *.db，不把 .log 当库；且不重复
        assert!(names.iter().all(|n| !n.ends_with(".log")), "混入日志文件: {:?}", names);
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "输出应稳定排序: {:?}", names);

        // 删库后清单要跟着少
        reg.drop_db("test_lsdb_other").unwrap();
        let names = reg.list_databases();
        assert!(!names.contains(&"test_lsdb_other".to_string()), "删了还在: {:?}", names);

        reg.shutdown();
        for b in [main, other] {
            let (d, l) = paths(b);
            let _ = std::fs::remove_file(d);
            let _ = std::fs::remove_file(l);
        }
    }
}
