use std::collections::HashMap;
use std::sync::Arc;

use crate::config::PAGE_SIZE;
use crate::recovery::log_record::TxnId;
use crate::recovery::lsn::INVALID_LSN;
use crate::storage::buffer_pool::BufferPool;
use crate::storage::free_page_manager::FreePageManager;
use crate::storage::page::Page;
use crate::storage::page_header::{PageHeader, LOGGED_HEADER_SIZE, PAGE_HEADER_SIZE};
use crate::storage::page_ops::WalContext;
use crate::table::{Column, Table};
use crate::types::PageId;
const FIRST_CATALOG_PAGE_ID: PageId = 2;

const CATALOG_MAGIC: u32 = 0x4341544C;

const CATALOG_VERSION: u32 = 2;

const CATALOG_PAGE_HEADER_SIZE: usize = 16;

const CATALOG_TXN_ID: TxnId = 0;

#[derive(Debug, Clone)]
pub struct TableMeta {
    pub name: String,
    pub columns: Vec<Column>,
    pub first_data_page: PageId,
    pub page_count: u32,
    pub record_count: u32,
    pub data_pages: Vec<PageId>,
    pub checks: Vec<String>,
}

impl TableMeta {
    /// 表元数据序列化成字节
    pub fn serialize(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        let name_bytes = self.name.as_bytes();
        buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(name_bytes);

        buf.extend_from_slice(&self.first_data_page.to_le_bytes());
        buf.extend_from_slice(&self.page_count.to_le_bytes());
        buf.extend_from_slice(&self.record_count.to_le_bytes());

        buf.extend_from_slice(&(self.data_pages.len() as u16).to_le_bytes());
        for &page_id in &self.data_pages {
            buf.extend_from_slice(&page_id.to_le_bytes());
        }

        buf.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        for col in &self.columns {
            buf.extend_from_slice(&col.serialize());
        }

        buf.extend_from_slice(&(self.checks.len() as u16).to_le_bytes());
        for cond in &self.checks {
            let cb = cond.as_bytes();
            buf.extend_from_slice(&(cb.len() as u16).to_le_bytes());
            buf.extend_from_slice(cb);
        }

        buf
    }

    /// 按版本还原表元数据
    pub fn deserialize(data: &[u8], offset: &mut usize, version: u32) -> std::io::Result<Self> {
        if *offset + 2 > data.len() {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for table name length"));
        }
        let name_len = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize;
        *offset += 2;

        if *offset + name_len > data.len() {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for table name"));
        }
        let name = std::str::from_utf8(&data[*offset..*offset + name_len])
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("Invalid UTF-8 in table name: {}", e)))?
            .to_string();
        *offset += name_len;

        if *offset + 12 > data.len() {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for table metadata"));
        }
        let first_data_page = u32::from_le_bytes(data[*offset..*offset + 4].try_into().unwrap());
        *offset += 4;
        let page_count = u32::from_le_bytes(data[*offset..*offset + 4].try_into().unwrap());
        *offset += 4;
        let record_count = u32::from_le_bytes(data[*offset..*offset + 4].try_into().unwrap());
        *offset += 4;

        if *offset + 2 > data.len() {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for data_pages length"));
        }
        let data_pages_len = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize;
        *offset += 2;

        let mut data_pages = Vec::with_capacity(data_pages_len);
        for _ in 0..data_pages_len {
            if *offset + 4 > data.len() {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for data_page id"));
            }
            let page_id = u32::from_le_bytes(data[*offset..*offset + 4].try_into().unwrap());
            *offset += 4;
            data_pages.push(page_id);
        }

        if *offset + 2 > data.len() {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for column count"));
        }
        let column_count = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize;
        *offset += 2;

        let mut columns = Vec::with_capacity(column_count);
        for _ in 0..column_count {
            let col = Column::deserialize(data, offset)?;
            columns.push(col);
        }

        let checks = if version >= 2 {
            if *offset + 2 > data.len() {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for check count"));
            }
            let n = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize;
            *offset += 2;
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                if *offset + 2 > data.len() {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for check length"));
                }
                let len = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize;
                *offset += 2;
                if *offset + len > data.len() {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for check text"));
                }
                let s = std::str::from_utf8(&data[*offset..*offset + len])
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("check text: {}", e)))?
                    .to_string();
                *offset += len;
                v.push(s);
            }
            v
        } else {
            let promoted: Vec<String> = columns.iter().filter_map(|c| c.check.clone()).collect();
            for col in &mut columns { col.check = None; }
            promoted
        };

        Ok(Self {
            name,
            columns,
            first_data_page,
            page_count,
            record_count,
            data_pages,
            checks,
        })
    }
}

pub struct Catalog {
    buffer_pool: Arc<BufferPool>,
    tables: HashMap<String, TableMeta>,
    catalog_page_ids: Vec<PageId>,
    dirty: bool,
}

impl Catalog {
    /// 建一个空目录
    pub fn new(buffer_pool: Arc<BufferPool>) -> Self {
        Self {
            buffer_pool,
            tables: HashMap::new(),
            catalog_page_ids: vec![FIRST_CATALOG_PAGE_ID],
            dirty: false,
        }
    }
    /// 建目录专用的事务上下文
    fn catalog_wal(&self) -> WalContext {
        WalContext::with_txn(
            self.buffer_pool.log_manager().clone(),
            CATALOG_TXN_ID,
            INVALID_LSN,
        )
    }
    /// 算单页可放条目字节数
    fn max_entries_bytes_per_page() -> usize {
        PAGE_SIZE - PAGE_HEADER_SIZE - CATALOG_PAGE_HEADER_SIZE
    }

    /// 按名字打开表
    pub fn open_table(&self, name: &str) -> std::io::Result<Table> {
        let meta = self.tables.get(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("Table '{}' not found", name))
        })?;
        Table::from_meta(meta, self.buffer_pool.clone())
    }

    /// 把一页目录写进缓冲页
    fn write_catalog_page_to_buffer(page: &mut crate::storage::page::Page, table_entries: &[Vec<u8>], next_page_id: PageId) {
        PageHeader::new().write_to_page(page);

        let ph = PAGE_HEADER_SIZE;
        page.write_data(ph, &CATALOG_MAGIC.to_le_bytes());
        page.write_data(ph + 4, &CATALOG_VERSION.to_le_bytes());
        page.write_data(ph + 8, &(table_entries.len() as u32).to_le_bytes());
        page.write_data(ph + 12, &next_page_id.to_le_bytes());

        let mut offset = ph + CATALOG_PAGE_HEADER_SIZE;
        for entry in table_entries {
            page.write_data(offset, entry);
            offset += entry.len();
        }
    }

    /// 读一页目录并登记表
    fn load_one_catalog_page(page_id: PageId, buffer_pool: &Arc<BufferPool>, tables: &mut HashMap<String, TableMeta>) -> std::io::Result<(u32, PageId)> {
        let page_ref = buffer_pool.fetch_page(page_id)?;
        let page = page_ref.read().unwrap();

        let ph = PAGE_HEADER_SIZE;
        let data = page.read_data(ph, PAGE_SIZE - ph);

        if data.len() < 4 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Catalog page too small"));
        }

        let magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
        if magic != CATALOG_MAGIC {
            return Ok((0, 0));
        }

        if data.len() < CATALOG_PAGE_HEADER_SIZE {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Not enough data for catalog page header"));
        }

        let version = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let table_count = u32::from_le_bytes(data[8..12].try_into().unwrap());
        let next_page_id = u32::from_le_bytes(data[12..16].try_into().unwrap());

        let mut offset = CATALOG_PAGE_HEADER_SIZE;
        for _ in 0..table_count {
            let meta = TableMeta::deserialize(data, &mut offset, version)?;
            tables.insert(meta.name.clone(), meta);
        }

        Ok((table_count, next_page_id))
    }

    /// 遍历链表加载全部目录
    pub fn load(buffer_pool: Arc<BufferPool>) -> std::io::Result<Self> {
        let mut tables = HashMap::new();
        let mut catalog_page_ids = vec![FIRST_CATALOG_PAGE_ID];

        let (_, next_page_id) = Self::load_one_catalog_page(FIRST_CATALOG_PAGE_ID, &buffer_pool, &mut tables)?;

        let mut current_page_id = next_page_id;
        while current_page_id != 0 {
            catalog_page_ids.push(current_page_id);
            let (_, next) = Self::load_one_catalog_page(current_page_id, &buffer_pool, &mut tables)?;
            current_page_id = next;
        }

        Ok(Self {
            buffer_pool,
            tables,
            catalog_page_ids,
            dirty: false,
        })
    }
    /// 按目录重建空闲页位图
    pub fn rebuild_free_bitmap(&self, free_mgr: &mut FreePageManager) {
        free_mgr.reset();

        free_mgr.mark_used(0);
        free_mgr.mark_used(1);

        for &page_id in &self.catalog_page_ids {
            free_mgr.mark_used(page_id);
        }

        for meta in self.tables.values() {
            free_mgr.mark_used(meta.first_data_page);
            for &page_id in &meta.data_pages {
                free_mgr.mark_used(page_id);
            }
        }
    }

    /// 把目录按页分组写回
    pub fn flush(&mut self, free_mgr: &mut FreePageManager) -> std::io::Result<()> {
        let all_entries: Vec<Vec<u8>> = self.tables.values()
            .map(|meta| meta.serialize())
            .collect();

        let max_bytes = Self::max_entries_bytes_per_page();

        let mut pages_data: Vec<Vec<Vec<u8>>> = Vec::new();
        let mut current_page_entries: Vec<Vec<u8>> = Vec::new();
        let mut current_page_used: usize = 0;

        for entry in &all_entries {
            let entry_len = entry.len();
            if current_page_used + entry_len > max_bytes && !current_page_entries.is_empty() {
                pages_data.push(std::mem::take(&mut current_page_entries));
                current_page_used = 0;
            }
            current_page_entries.push(entry.clone());
            current_page_used += entry_len;
        }
        if !current_page_entries.is_empty() {
            pages_data.push(current_page_entries);
        }

        if pages_data.is_empty() {
            pages_data.push(Vec::new());
        }

        if self.catalog_page_ids.is_empty() {
            self.catalog_page_ids.push(FIRST_CATALOG_PAGE_ID);
        }

        while self.catalog_page_ids.len() < pages_data.len() {
            let new_page_id = free_mgr.find_free_page()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "No free pages for catalog extension"))?;
            free_mgr.mark_used(new_page_id);
            self.catalog_page_ids.push(new_page_id);
        }

        while self.catalog_page_ids.len() > pages_data.len() {
            let removed_page_id = self.catalog_page_ids.pop().unwrap();
            if removed_page_id != FIRST_CATALOG_PAGE_ID {
                free_mgr.mark_free(removed_page_id);
            }
        }

        free_mgr.mark_used(FIRST_CATALOG_PAGE_ID);

        let mut wal = self.catalog_wal();
        let mut wrote_log = false;

        for (i, entries) in pages_data.iter().enumerate() {
            let page_id = self.catalog_page_ids[i];
            let next_page_id = if i + 1 < pages_data.len() {
                self.catalog_page_ids[i + 1]
            } else {
                0
            };

            let mut target = Page::new(page_id);
            Self::write_catalog_page_to_buffer(&mut target, entries, next_page_id);

            let used_len = PAGE_HEADER_SIZE
                + CATALOG_PAGE_HEADER_SIZE
                + entries.iter().map(|e| e.len()).sum::<usize>();

            let page_ref = self.buffer_pool.fetch_page(page_id)?;
            let mut page = page_ref.write().unwrap();

            let before = page.read_data(0, used_len);
            let after = target.read_data(0, used_len);

            if before == after {
                continue;
            }

            wal.log_write(page_id, 0, before.to_vec(), after);
            page.write_data(0, after);
            PageHeader::write_page_lsn(&mut page, wal.last_lsn());
            wrote_log = true;
        }

        free_mgr.flush(&self.buffer_pool)?;

        if wrote_log {
            self.buffer_pool.log_manager().flush()?;
        }

        self.dirty = false;
        Ok(())
    }

    /// 建表并持久化
    pub fn create_table(
        &mut self,
        name: String,
        columns: Vec<Column>,
        checks: Vec<crate::sql::ast::Expr>,
        free_mgr: &mut FreePageManager,
    ) -> std::io::Result<Table> {
        if self.tables.contains_key(&name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("Table '{}' already exists", name),
            ));
        }

        let first_data_page = free_mgr.find_free_page().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::Other, "No free pages available")
        })?;
        free_mgr.mark_used(first_data_page);

        let header_before = {
            let page_ref = self.buffer_pool.fetch_page(first_data_page)?;
            let page = page_ref.read().unwrap();
            page.read_data(0, LOGGED_HEADER_SIZE).to_vec()
        };

        let table = Table::new(name.clone(), columns.clone(), first_data_page, self.buffer_pool.clone(), checks)?;

        {
            let page_ref = self.buffer_pool.fetch_page(first_data_page)?;
            let mut page = page_ref.write().unwrap();
            let header_after = page.read_data(0, LOGGED_HEADER_SIZE).to_vec();

            let mut wal = self.catalog_wal();
            wal.log_write(first_data_page, 0, header_before, &header_after);
            PageHeader::write_page_lsn(&mut page, wal.last_lsn());
        }

        self.buffer_pool.log_manager().flush()?;
        let meta = TableMeta {
            name: name.clone(),
            columns,
            first_data_page,
            page_count: 1,
            record_count: 0,
            data_pages: vec![first_data_page],
            checks: table.checks().iter().map(|r| r.raw.clone()).collect(),
        };
        self.tables.insert(name, meta);
        self.dirty = true;

        self.flush(free_mgr)?;

        Ok(table)
    }

    /// 删表并释放页
    pub fn drop_table(&mut self, name: &str, free_mgr: &mut FreePageManager) -> std::io::Result<()> {
        let meta = self.tables.remove(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("Table '{}' not found", name))
        })?;

        for &page_id in &meta.data_pages {
            free_mgr.mark_free(page_id);
        }

        self.dirty = true;
        self.flush(free_mgr)?;

        Ok(())
    }

    /// 查表元数据
    pub fn get_table_meta(&self, name: &str) -> Option<&TableMeta> {
        self.tables.get(name)
    }

    /// 列出所有表名
    pub fn list_tables(&self) -> Vec<&str> {
        self.tables.keys().map(|s| s.as_str()).collect()
    }

    /// 改页数行数并刷盘
    pub fn update_table_meta(&mut self, name: &str, page_count: u32, record_count: u32, data_pages: Vec<PageId>, free_mgr: &mut FreePageManager) -> std::io::Result<()> {
        if let Some(meta) = self.tables.get_mut(name) {
            meta.page_count = page_count;
            meta.record_count = record_count;
            meta.data_pages = data_pages;
            self.dirty = true;
            self.flush(free_mgr)?;
        }
        Ok(())
    }

    /// 只改行数不刷盘
    pub fn set_record_count(&mut self, name: &str, record_count: u32) {
        if let Some(meta) = self.tables.get_mut(name) {
            meta.record_count = record_count;
            self.dirty = true;
        }
    }

    /// 同步列定义并刷盘
    pub fn update_columns(&mut self, table_name: &str, columns: &[Column], free_mgr: &mut FreePageManager) -> std::io::Result<()> {
        let meta = self.tables.get_mut(table_name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("Table '{}' not found", table_name))
        })?;
        meta.columns = columns.to_vec();
        self.dirty = true;
        self.flush(free_mgr)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::log_manager::LogManager;
    use crate::storage::disk_manager::DiskManager;

    /// 测试 CHECK 段往返
    #[test]
    fn test_table_meta_checks_roundtrip() {
        let meta = TableMeta {
            name: "t".into(),
            columns: vec![Column::int("id"), Column::int("age")],
            first_data_page: 3,
            page_count: 1,
            record_count: 0,
            data_pages: vec![3],
            checks: vec!["(age >= 18)".into(), "((age >= 18) AND (age <= 65))".into()],
        };

        let buf = meta.serialize();
        let mut off = 0usize;
        let back = TableMeta::deserialize(&buf, &mut off, 2).unwrap();

        assert_eq!(back.checks, meta.checks);
        assert_eq!(back.name, "t");
        assert_eq!(off, buf.len(), "读完 checks 段应恰好到条目末尾");
    }

    /// 测试旧格式提升为表级
    #[test]
    fn test_v1_entry_promotes_column_check() {
        let mut col = Column::int("age");
        col.check = Some("(age >= 18)".into());
        let cols = vec![col];

        let name = b"t";
        let mut buf = Vec::new();
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(name);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&(cols.len() as u16).to_le_bytes());
        for c in &cols {
            buf.extend_from_slice(&c.serialize());
        }

        let mut off = 0usize;
        let meta = TableMeta::deserialize(&buf, &mut off, 1).unwrap();

        assert_eq!(meta.checks, vec!["(age >= 18)".to_string()], "旧格式的列级 CHECK 应提升为表级");
        assert!(meta.columns[0].check.is_none(), "提升之后列上不该再留副本");
        assert_eq!(off, buf.len(), "v1 条目应恰好读到末尾，不能多吃字节");
    }

    /// 建测试用目录环境
    fn setup(tag: &str) -> (Arc<BufferPool>, FreePageManager) {
        let test_file = format!("./data/test_catalog_{}.db", tag);
        let _ = std::fs::remove_file(&test_file);
        std::fs::create_dir_all("./data").unwrap();

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&test_file)
            .unwrap();

        let dm = DiskManager::from_file(file);
        let test_log = format!("./data/test_catalog_{}.log", tag);
        let _ = std::fs::remove_file(&test_log);
        let lm = Arc::new(LogManager::from_path(&test_log).unwrap());
        let bp = Arc::new(BufferPool::new(dm, lm));

        for pid in 0..100u32 {
            let _pref = bp.fetch_page(pid).unwrap();
        }

        let mut fpm = FreePageManager::new(crate::config::PAGE_SIZE as u64, 1024);
        fpm.mark_used(0);
        fpm.mark_used(1);
        fpm.mark_used(2);

        (bp, fpm)
    }

    /// 测试建表与列表
    #[test]
    fn test_create_and_list_tables() {
        let (bp, mut fpm) = setup("create_list");
        let mut catalog = Catalog::new(bp);

        let cols = vec![
            Column::int("id").not_null().auto_increment(),
            Column::varchar("name", 50).not_null().default_varchar("unknown"),
        ];

        let _table = catalog.create_table("users".into(), cols.clone(), Vec::new(), &mut fpm).unwrap();

        let tables = catalog.list_tables();
        assert_eq!(tables, vec!["users"]);

        let meta = catalog.get_table_meta("users").unwrap();
        assert_eq!(meta.columns.len(), 2);
        assert_eq!(meta.first_data_page, 3);
        assert_eq!(meta.data_pages, vec![3]);
    }

    /// 测试重名表被拒
    #[test]
    fn test_duplicate_table_rejected() {
        let (bp, mut fpm) = setup("dup");
        let mut catalog = Catalog::new(bp);

        let cols = vec![Column::int("id")];
        let _t1 = catalog.create_table("test".into(), cols.clone(), Vec::new(), &mut fpm).unwrap();
        let result = catalog.create_table("test".into(), cols, Vec::new(), &mut fpm);
        assert!(result.is_err());
    }

    /// 测试删表
    #[test]
    fn test_drop_table() {
        let (bp, mut fpm) = setup("drop");
        let mut catalog = Catalog::new(bp);

        let cols = vec![Column::int("id")];
        let _t = catalog.create_table("temp".into(), cols, Vec::new(), &mut fpm).unwrap();
        assert_eq!(catalog.list_tables().len(), 1);

        catalog.drop_table("temp", &mut fpm).unwrap();
        assert!(catalog.list_tables().is_empty());
    }

    /// 测试重启后元数据还在
    #[test]
    fn test_persistence_roundtrip() {
        let (bp, mut fpm) = setup("persist");
        let mut catalog = Catalog::new(bp.clone());

        let cols = vec![
            Column::int("id").not_null().auto_increment(),
            Column::varchar("name", 100).default_varchar("N/A"),
        ];
        let _t = catalog.create_table("persist_test".into(), cols.clone(), Vec::new(), &mut fpm).unwrap();

        let catalog2 = Catalog::load(bp).unwrap();
        let meta = catalog2.get_table_meta("persist_test").unwrap();
        assert_eq!(meta.columns.len(), 2);
        assert_eq!(meta.columns[0].name, "id");
        assert_eq!(meta.columns[1].name, "name");
        assert!(meta.columns[0].auto_increment);
        assert_eq!(meta.data_pages, vec![3]);
    }
    /// 测试目录跨多页
    #[test]
    fn test_multi_page_catalog() {
        let (bp, mut fpm) = setup("multipage");
        let mut catalog = Catalog::new(bp.clone());

        let num_tables = 50;
        for i in 0..num_tables {
            let cols = vec![
                Column::int("id"),
                Column::varchar(&format!("col_{}", i), 20),
            ];
            let table_name = format!("table_{:03}", i);
            let _t = catalog.create_table(table_name, cols, Vec::new(), &mut fpm).unwrap();
        }

        assert_eq!(catalog.list_tables().len(), num_tables);

        let catalog2 = Catalog::load(bp).unwrap();
        assert_eq!(catalog2.list_tables().len(), num_tables);

        for i in [0, 10, 25, 49] {
            let table_name = format!("table_{:03}", i);
            let meta = catalog2.get_table_meta(&table_name).unwrap();
            assert_eq!(meta.name, table_name);
            assert_eq!(meta.columns.len(), 2);
            assert_eq!(meta.data_pages.len(), 1);
        }
    }
}
