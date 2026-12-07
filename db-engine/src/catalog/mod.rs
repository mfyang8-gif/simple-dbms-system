// src/catalog/mod.rs
//
// 【模块职责】
// 目录管理器：管理所有表的元数据（DDL），并提供持久化能力。
// 类比 Java：相当于数据库的 System Catalog / Data Dictionary。
//
// 【磁盘布局 — 多页链表结构】
// Page 2: Catalog Head Page
//   [PageHeader: 16B] [u32 magic=0x4341544C] [u32 version=1]
//   [u32 table_count_on_page] [u32 next_catalog_page_id]
//   [TableEntry1][TableEntry2]...
//
// Page N: Catalog Extension Page（可选，链表后续节点）
//   [PageHeader: 16B] [u32 magic=0x4341544C] [u32 version=1]
//   [u32 table_count_on_page] [u32 next_catalog_page_id]
//   [TableEntryN][TableEntryN+1]...
//
// 每个 TableEntry:
//   [u16 name_len][name_bytes]
//   [u32 first_data_page][u32 page_count][u32 record_count]
//   [u16 data_pages_len][page_id_1][page_id_2]...
//   [u16 column_count]
//   [Column1.serialize()][Column2.serialize()]...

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
/// 第一个 Catalog 页固定在 Page 2
const FIRST_CATALOG_PAGE_ID: PageId = 2;

/// Catalog 魔数
const CATALOG_MAGIC: u32 = 0x4341544C; // "CATL"

/// Catalog 版本号
///
/// v1 → v2：表条目末尾增加 CHECK 约束段（`[u16 条数][每条 u16 长度 + 文本]`）。
/// 读 v1 文件时不会去读这一段，CHECK 从列定义里提升，因此旧库可以直接打开；
/// 下次 flush 自动升级成 v2。
const CATALOG_VERSION: u32 = 2;

/// Catalog 页内头部（不含 PageHeader）
/// magic(4) + version(4) + table_count(4) + next_page_id(4) = 16 bytes
const CATALOG_PAGE_HEADER_SIZE: usize = 16;


/// Catalog 使用的保留事务号。
///
/// 0 不会被 TransactionManager 分配（它从 1 开始），也永远不会出现在 txn_table 里：
/// analyze 只对 Begin 建条目，undo 只遍历 txn_table。
/// 所以 txn 0 的 Update 只被 redo 重放、永不被 undo 撤销——正是“系统事务”的语义。
const CATALOG_TXN_ID: TxnId = 0;

/// 单张表的元数据
#[derive(Debug, Clone)]
pub struct TableMeta {
    pub name: String,
    pub columns: Vec<Column>,
    pub first_data_page: PageId,
    pub page_count: u32,
    pub record_count: u32,
    /// 该表所有数据页的页号列表（可能不连续）
    pub data_pages: Vec<PageId>,
    /// 表级 CHECK 约束的条件文本（每条一个表达式，比如 `(age >= 18)`）
    ///
    /// 存文本而不是 AST：AST 每加一个变体二进制格式就要升版本，
    /// 文本只要 lexer/parser 能读回来就永远兼容。
    /// CATALOG_VERSION 1 的旧文件没有这一段，读出来是空 Vec。
    pub checks: Vec<String>,
}

impl TableMeta {
    /// 序列化表元数据
    pub fn serialize(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        let name_bytes = self.name.as_bytes();
        buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(name_bytes);

        buf.extend_from_slice(&self.first_data_page.to_le_bytes());
        buf.extend_from_slice(&self.page_count.to_le_bytes());
        buf.extend_from_slice(&self.record_count.to_le_bytes());

        // 序列化 data_pages 列表
        buf.extend_from_slice(&(self.data_pages.len() as u16).to_le_bytes());
        for &page_id in &self.data_pages {
            buf.extend_from_slice(&page_id.to_le_bytes());
        }

        buf.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        for col in &self.columns {
            buf.extend_from_slice(&col.serialize());
        }

        // 表级 CHECK 约束（CATALOG_VERSION >= 2）
        // [u16 条数][每条: u16 长度 + 文本]
        buf.extend_from_slice(&(self.checks.len() as u16).to_le_bytes());
        for cond in &self.checks {
            let cb = cond.as_bytes();
            buf.extend_from_slice(&(cb.len() as u16).to_le_bytes());
            buf.extend_from_slice(cb);
        }

        buf
    }

    /// 反序列化表元数据。
    ///
    /// `version` 是所在 Catalog 页的格式版本：1 号格式没有表级 CHECK 段，
    /// CHECK 挂在 `Column::check` 上；2 号格式多了末尾的 checks 段。
    /// 必须按版本分支读，否则读旧库时会把下一条表的字节当成 CHECK 条数。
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

        // 反序列化 data_pages 列表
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

        // 表级 CHECK 约束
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
            // 1 号格式：CHECK 存在列上，读出来提升为表级，不丢约束。
            // 顺手把列上的副本清掉：下次 flush 就只写 checks 段，不会两份并存。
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

/// 目录管理器：管理所有表的元数据（支持多页链表存储）
pub struct Catalog {
    buffer_pool: Arc<BufferPool>,
    tables: HashMap<String, TableMeta>,
    /// 当前 Catalog 链使用的页号列表（第一项恒为 FIRST_CATALOG_PAGE_ID）
    catalog_page_ids: Vec<PageId>,
    dirty: bool,
}
/// 为 Catalog 的页写操作创建“系统事务”上下文（txn 0）。

impl Catalog {
    /// 创建新的 Catalog（空）
    pub fn new(buffer_pool: Arc<BufferPool>) -> Self {
        Self {
            buffer_pool,
            tables: HashMap::new(),
            catalog_page_ids: vec![FIRST_CATALOG_PAGE_ID],
            dirty: false,
        }
    }
    fn catalog_wal(&self) -> WalContext {
        WalContext::with_txn(
            self.buffer_pool.log_manager().clone(),
            CATALOG_TXN_ID,
            INVALID_LSN,
        )
    }
    /// 每个 Catalog 页可用于 TableEntry 的最大字节数
    fn max_entries_bytes_per_page() -> usize {
        PAGE_SIZE - PAGE_HEADER_SIZE - CATALOG_PAGE_HEADER_SIZE
    }

    /// 从元数据构建 Table 对象（重启恢复时使用）
    pub fn open_table(&self, name: &str) -> std::io::Result<Table> {
        let meta = self.tables.get(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("Table '{}' not found", name))
        })?;
        Table::from_meta(meta, self.buffer_pool.clone())
    }

    /// 将一个 Catalog 页的内容写入 BufferPool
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

    /// 从磁盘加载单个 Catalog 页，返回本页信息（表数量、下一页 ID）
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

    /// 从磁盘加载 Catalog（遍历链表）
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
    /// 恢复期重建空闲页位图（派生状态，不进 WAL）。
    ///
    /// 以 Catalog 为权威，重新标记：
    ///   page 0（FileHeader）、page 1（位图自身）、Catalog 链上的每一页、
    ///   每张表的 first_data_page 与全部 data_pages。
    /// 其余一律视为空闲——崩溃瞬间“已分配但还没来得及写进 Catalog”的孤儿页，
    /// 正好在这里被回收，而不是被永久标记为已用。
    pub fn rebuild_free_bitmap(&self, free_mgr: &mut FreePageManager) {
        free_mgr.reset();

        free_mgr.mark_used(0); // FileHeader
        free_mgr.mark_used(1); // 位图自己所在的页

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

    /// 持久化 Catalog 到磁盘（支持多页链表，需要 FreePageManager 分配扩展页）
    pub fn flush(&mut self, free_mgr: &mut FreePageManager) -> std::io::Result<()> {
        let all_entries: Vec<Vec<u8>> = self.tables.values()
            .map(|meta| meta.serialize())
            .collect();

        let max_bytes = Self::max_entries_bytes_per_page();

        // 将表条目按页容量分组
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

        // 空 Catalog 也要保证至少首页
        if pages_data.is_empty() {
            pages_data.push(Vec::new());
        }

        // 确保首页在列表中
        if self.catalog_page_ids.is_empty() {
            self.catalog_page_ids.push(FIRST_CATALOG_PAGE_ID);
        }

        // 为超出的页分配新的扩展页
        while self.catalog_page_ids.len() < pages_data.len() {
            let new_page_id = free_mgr.find_free_page()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "No free pages for catalog extension"))?;
            free_mgr.mark_used(new_page_id);
            self.catalog_page_ids.push(new_page_id);
        }

        // 释放多余的旧扩展页
        while self.catalog_page_ids.len() > pages_data.len() {
            let removed_page_id = self.catalog_page_ids.pop().unwrap();
            if removed_page_id != FIRST_CATALOG_PAGE_ID {
                free_mgr.mark_free(removed_page_id);
            }
        }

        // 确保首页被标记为已使用
        free_mgr.mark_used(FIRST_CATALOG_PAGE_ID);

        // 写入所有 Catalog 页（设置链表指针）
        // 每一页的字节修改都必须进 WAL：否则崩溃后 redo 没有任何东西可重放，表定义直接丢。
        let mut wal = self.catalog_wal();
        let mut wrote_log = false;

        for (i, entries) in pages_data.iter().enumerate() {
            let page_id = self.catalog_page_ids[i];
            let next_page_id = if i + 1 < pages_data.len() {
                self.catalog_page_ids[i + 1]
            } else {
                0
            };

            // 先在临时页上生成目标内容，作为 after image
            let mut target = Page::new(page_id);
            Self::write_catalog_page_to_buffer(&mut target, entries, next_page_id);

            let used_len = PAGE_HEADER_SIZE
                + CATALOG_PAGE_HEADER_SIZE
                + entries.iter().map(|e| e.len()).sum::<usize>();

            let page_ref = self.buffer_pool.fetch_page(page_id)?;
            let mut page = page_ref.write().unwrap();

            let before = page.read_data(0, used_len);
            let after = target.read_data(0, used_len);

            // 内容没变就不记日志：否则每次 DDL 都重写整个 Catalog，日志线性膨胀
            if before == after {
                continue;
            }

            // WAL 先行：先 append 日志，再改内存，最后点亮 pageLSN
            wal.log_write(page_id, 0, before.to_vec(), after);
            page.write_data(0, after);
            PageHeader::write_page_lsn(&mut page, wal.last_lsn());
            wrote_log = true;
        }

        // 同步 FreePageManager 位图到 BufferPool（派生状态，不记日志，恢复时重建）
        free_mgr.flush(&self.buffer_pool)?;

        // ★ 必须在这里自己 fsync：server 模式根本不会走到 Database::shutdown
        if wrote_log {
            self.buffer_pool.log_manager().flush()?;
        }

        self.dirty = false;
        Ok(())
    }

    /// 创建一张新表。`checks` 是表级 CHECK 条件，空 Vec = 无约束。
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

        // 分配第一个数据页
        let first_data_page = free_mgr.find_free_page().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::Other, "No free pages available")
        })?;
        free_mgr.mark_used(first_data_page);

        // Table::new 会往 first_data_page 写 16 字节页头，这一步也必须进 WAL：
        // 否则崩溃后该页是 0，首条 INSERT 会误判“页满”并白白浪费一页。
        let header_before = {
            let page_ref = self.buffer_pool.fetch_page(first_data_page)?;
            let page = page_ref.read().unwrap();
            page.read_data(0, LOGGED_HEADER_SIZE).to_vec()
        };

        // 创建 Table（自动初始化 Slotted Page 页头）
        let table = Table::new(name.clone(), columns.clone(), first_data_page, self.buffer_pool.clone(), checks)?;

        {
            let page_ref = self.buffer_pool.fetch_page(first_data_page)?;
            let mut page = page_ref.write().unwrap();
            let header_after = page.read_data(0, LOGGED_HEADER_SIZE).to_vec();

            let mut wal = self.catalog_wal();
            wal.log_write(first_data_page, 0, header_before, &header_after);
            PageHeader::write_page_lsn(&mut page, wal.last_lsn());
        }

        // 页头初始化的日志立即落盘；Catalog 页的日志随后会在 flush 里一起落盘
        self.buffer_pool.log_manager().flush()?;
        // 记录元数据
        let meta = TableMeta {
            name: name.clone(),
            columns,
            first_data_page,
            page_count: 1,
            record_count: 0,
            data_pages: vec![first_data_page],
            // 存文本形态：打开表时再解析回 AST
            checks: table.checks().iter().map(|r| r.raw.clone()).collect(),
        };
        self.tables.insert(name, meta);
        self.dirty = true;

        // 自动持久化
        self.flush(free_mgr)?;

        Ok(table)
    }

    /// 删除一张表
    pub fn drop_table(&mut self, name: &str, free_mgr: &mut FreePageManager) -> std::io::Result<()> {
        let meta = self.tables.remove(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("Table '{}' not found", name))
        })?;

        // 释放所有数据页
        for &page_id in &meta.data_pages {
            free_mgr.mark_free(page_id);
        }

        self.dirty = true;
        self.flush(free_mgr)?;

        Ok(())
    }

    /// 获取表元数据
    pub fn get_table_meta(&self, name: &str) -> Option<&TableMeta> {
        self.tables.get(name)
    }

    /// 列出所有表名
    pub fn list_tables(&self) -> Vec<&str> {
        self.tables.keys().map(|s| s.as_str()).collect()
    }

    /// 更新表的元数据（插入/删除后调用）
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

    /// 只更新内存中的行数，**不刷盘**。
    ///
    /// 为什么单独开一个：`update_table_meta` 末尾会 `flush` 整个 Catalog 页，
    /// 那是为「开新页」这种低频事件准备的。DML 每插一行都调它等于每行重写一次
    /// 目录页。这里只标脏，真正的落盘交给 `Database::shutdown` 的 `catalog.flush`。
    pub fn set_record_count(&mut self, name: &str, record_count: u32) {
        if let Some(meta) = self.tables.get_mut(name) {
            meta.record_count = record_count;
            self.dirty = true;
        }
    }

    /// 同步表的列定义到 Catalog 并持久化（ALTER 操作后调用）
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

    /// CATALOG_VERSION 2 的表条目：checks 段要能原样往返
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

    /// CATALOG_VERSION 1 的表条目：末尾没有 checks 段，列上带着 CHECK。
    /// 读的时候必须（a）不去读不存在的段，（b）把列上的约束提升到表级。
    #[test]
    fn test_v1_entry_promotes_column_check() {
        // 手工拼 v1 字节：模拟一个真实存在的旧库
        let mut col = Column::int("age");
        col.check = Some("(age >= 18)".into());
        let cols = vec![col];

        let name = b"t";
        let mut buf = Vec::new();
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(name);
        buf.extend_from_slice(&3u32.to_le_bytes());   // first_data_page
        buf.extend_from_slice(&1u32.to_le_bytes());   // page_count
        buf.extend_from_slice(&0u32.to_le_bytes());   // record_count
        buf.extend_from_slice(&1u16.to_le_bytes());   // data_pages 数量
        buf.extend_from_slice(&3u32.to_le_bytes());   // data_pages[0]
        buf.extend_from_slice(&(cols.len() as u16).to_le_bytes());
        for c in &cols {
            buf.extend_from_slice(&c.serialize());
        }
        // 注意：这里不写 checks 段

        let mut off = 0usize;
        let meta = TableMeta::deserialize(&buf, &mut off, 1).unwrap();

        assert_eq!(meta.checks, vec!["(age >= 18)".to_string()], "旧格式的列级 CHECK 应提升为表级");
        assert!(meta.columns[0].check.is_none(), "提升之后列上不该再留副本");
        assert_eq!(off, buf.len(), "v1 条目应恰好读到末尾，不能多吃字节");
    }

    // 每个测试用自己的文件：测试默认并行跑，共用一个固定文件名时
    // 一个测试的 remove_file 会删掉另一个正在写的文件，报 PermissionDenied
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

        // 预分配足够的页（支持多页 Catalog 扩展）
        for pid in 0..100u32 {
            let _pref = bp.fetch_page(pid).unwrap();
        }

        let mut fpm = FreePageManager::new(crate::config::PAGE_SIZE as u64, 1024);
        fpm.mark_used(0); // FileHeader
        fpm.mark_used(1); // 位图页
        fpm.mark_used(2); // Catalog 首页

        (bp, fpm)
    }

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
        assert_eq!(meta.first_data_page, 3); // 0/1/2 是系统页
        assert_eq!(meta.data_pages, vec![3]);
    }

    #[test]
    fn test_duplicate_table_rejected() {
        let (bp, mut fpm) = setup("dup");
        let mut catalog = Catalog::new(bp);

        let cols = vec![Column::int("id")];
        let _t1 = catalog.create_table("test".into(), cols.clone(), Vec::new(), &mut fpm).unwrap();
        let result = catalog.create_table("test".into(), cols, Vec::new(), &mut fpm);
        assert!(result.is_err());
    }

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

    #[test]
    fn test_persistence_roundtrip() {
        let (bp, mut fpm) = setup("persist");
        let mut catalog = Catalog::new(bp.clone());

        let cols = vec![
            Column::int("id").not_null().auto_increment(),
            Column::varchar("name", 100).default_varchar("N/A"),
        ];
        let _t = catalog.create_table("persist_test".into(), cols.clone(), Vec::new(), &mut fpm).unwrap();

        // 模拟重启：重新加载 Catalog
        let catalog2 = Catalog::load(bp).unwrap();
        let meta = catalog2.get_table_meta("persist_test").unwrap();
        assert_eq!(meta.columns.len(), 2);
        assert_eq!(meta.columns[0].name, "id");
        assert_eq!(meta.columns[1].name, "name");
        assert!(meta.columns[0].auto_increment);
        assert_eq!(meta.data_pages, vec![3]); // 0/1/2 是系统页
    }
    #[test]
    fn test_multi_page_catalog() {
        let (bp, mut fpm) = setup("multipage");
        let mut catalog = Catalog::new(bp.clone());

        // 创建大量表以触发多页扩展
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

        // 验证持久化后能正确加载（遍历链表）
        let catalog2 = Catalog::load(bp).unwrap();
        assert_eq!(catalog2.list_tables().len(), num_tables);

        // 随机验证几个表
        for i in [0, 10, 25, 49] {
            let table_name = format!("table_{:03}", i);
            let meta = catalog2.get_table_meta(&table_name).unwrap();
            assert_eq!(meta.name, table_name);
            assert_eq!(meta.columns.len(), 2);
            assert_eq!(meta.data_pages.len(), 1);
        }
    }
}