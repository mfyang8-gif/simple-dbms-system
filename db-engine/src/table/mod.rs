use crate::record::Record;
use crate::recovery::log_record::TxnId;
use crate::recovery::lsn::Lsn;
use crate::recovery::transaction::TransactionManager;
use crate::row::{Row, RowBuilder, RowCursor};
use crate::sql::ast::{expr_to_sql, Expr};
use crate::sql::executor::{eval_expr, Tri, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use crate::storage::buffer_pool::BufferPool;
use crate::storage::free_page_manager::FreePageManager;
use crate::storage::page_header::PageHeader;
use crate::storage::page_ops;
use crate::types::{PageId, RowId};

#[derive(Debug, Clone)]
pub enum ColumnType {
    Int,
    Varchar(usize),
}

impl ColumnType {
    /// 是否 INT 类型
    pub fn is_int(&self) -> bool {
        matches!(self, ColumnType::Int)
    }
}

#[derive(Debug, Clone)]
pub enum DefaultVal {
    Int(u32),
    Varchar(String),
}

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub col_type: ColumnType,
    pub nullable: bool,
    pub default_value: Option<DefaultVal>,
    pub auto_increment: bool,
    pub primary_key: bool,
    pub unique: bool,
    pub foreign_key: Option<(String, String)>,
    pub check: Option<String>,
}

impl Column {
    /// 建一个 INT 列
    pub fn int(name: &str) -> Self {
        Self {
            name: name.to_string(), col_type: ColumnType::Int,
            nullable: true, default_value: None, auto_increment: false,
            primary_key: false, unique: false, foreign_key: None, check: None,
        }
    }

    /// 建一个 VARCHAR 列
    pub fn varchar(name: &str, max_len: usize) -> Self {
        Self {
            name: name.to_string(), col_type: ColumnType::Varchar(max_len),
            nullable: true, default_value: None, auto_increment: false,
            primary_key: false, unique: false, foreign_key: None, check: None,
        }
    }

    /// 设成非空
    pub fn not_null(mut self) -> Self { self.nullable = false; self }
    /// 设 INT 默认值
    pub fn default_int(mut self, value: u32) -> Self { self.default_value = Some(DefaultVal::Int(value)); self }
    /// 设字符串默认值
    pub fn default_varchar(mut self, value: &str) -> Self { self.default_value = Some(DefaultVal::Varchar(value.to_string())); self }
    /// 设自增
    pub fn auto_increment(mut self) -> Self { self.auto_increment = true; self }
    /// 设主键
    pub fn primary_key(mut self) -> Self { self.primary_key = true; self.nullable = false; self.unique = true; self }
    /// 设唯一
    pub fn unique(mut self) -> Self { self.unique = true; self }
    /// 设外键引用
    pub fn references(mut self, table: &str, column: &str) -> Self { self.foreign_key = Some((table.to_string(), column.to_string())); self }

    /// 列定义序列化成字节
    pub fn serialize(&self) -> Vec<u8> {
        let mut buf = Vec::new();

        let nb = self.name.as_bytes();
        buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        buf.extend_from_slice(nb);

        match &self.col_type {
            ColumnType::Int => buf.push(0),
            ColumnType::Varchar(max_len) => {
                buf.push(1);
                buf.extend_from_slice(&(*max_len as u16).to_le_bytes());
            }
        }

        let flags = (if self.nullable { 1 } else { 0 })
            | (if self.auto_increment { 2 } else { 0 })
            | (if self.primary_key { 4 } else { 0 })
            | (if self.unique { 8 } else { 0 });
        buf.push(flags);

        match &self.default_value {
            None => buf.push(0),
            Some(DefaultVal::Int(v)) => {
                buf.push(1);
                buf.extend_from_slice(&v.to_le_bytes());
            }
            Some(DefaultVal::Varchar(s)) => {
                buf.push(2);
                let sb = s.as_bytes();
                buf.push(sb.len() as u8);
                buf.extend_from_slice(sb);
            }
        }

        match &self.foreign_key {
            None => buf.push(0),
            Some((table, column)) => {
                buf.push(1);
                let tb = table.as_bytes();
                buf.extend_from_slice(&(tb.len() as u16).to_le_bytes());
                buf.extend_from_slice(tb);
                let cb = column.as_bytes();
                buf.extend_from_slice(&(cb.len() as u16).to_le_bytes());
                buf.extend_from_slice(cb);
            }
        }

        match &self.check {
            None => buf.push(0),
            Some(condition) => {
                buf.push(1);
                let cb = condition.as_bytes();
                buf.extend_from_slice(&(cb.len() as u16).to_le_bytes());
                buf.extend_from_slice(cb);
            }
        }

        buf
    }

    /// 从字节还原列定义
    pub fn deserialize(data: &[u8], offset: &mut usize) -> std::io::Result<Self> {
        if *offset + 2 > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "column name length")); }
        let name_len = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize;
        *offset += 2;
        if *offset + name_len > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "column name")); }
        let name = std::str::from_utf8(&data[*offset..*offset + name_len])
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("column name: {}", e)))?.to_string();
        *offset += name_len;

        if *offset >= data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "col_type")); }
        let type_tag = data[*offset]; *offset += 1;
        let col_type = match type_tag {
            0 => ColumnType::Int,
            1 => {
                if *offset + 2 > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "varchar max_len")); }
                let max_len = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize;
                *offset += 2;
                ColumnType::Varchar(max_len)
            }
            _ => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("unknown type tag {}", type_tag))),
        };

        if *offset >= data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "flags")); }
        let flags = data[*offset]; *offset += 1;
        let nullable = (flags & 1) != 0;
        let auto_increment = (flags & 2) != 0;
        let primary_key = (flags & 4) != 0;
        let unique = (flags & 8) != 0;

        if *offset >= data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "default flag")); }
        let has_default = data[*offset]; *offset += 1;
        let default_value = match has_default {
            0 => None,
            1 => {
                if *offset + 4 > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "int default")); }
                let v = u32::from_le_bytes(data[*offset..*offset + 4].try_into().unwrap());
                *offset += 4;
                Some(DefaultVal::Int(v))
            }
            2 => {
                if *offset >= data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "varchar default len")); }
                let len = data[*offset] as usize; *offset += 1;
                if *offset + len > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "varchar default")); }
                let s = std::str::from_utf8(&data[*offset..*offset + len])
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("default: {}", e)))?.to_string();
                *offset += len;
                Some(DefaultVal::Varchar(s))
            }
            _ => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("unknown default tag {}", has_default))),
        };

        if *offset >= data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "fk flag")); }
        let has_fk = data[*offset]; *offset += 1;
        let foreign_key = if has_fk == 0 {
            None
        } else {
            if *offset + 2 > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "fk table len")); }
            let tbl_len = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize; *offset += 2;
            if *offset + tbl_len > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "fk table")); }
            let table = std::str::from_utf8(&data[*offset..*offset + tbl_len])
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("fk table: {}", e)))?.to_string();
            *offset += tbl_len;

            if *offset + 2 > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "fk col len")); }
            let col_len = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize; *offset += 2;
            if *offset + col_len > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "fk col")); }
            let column = std::str::from_utf8(&data[*offset..*offset + col_len])
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("fk column: {}", e)))?.to_string();
            *offset += col_len;
            Some((table, column))
        };

        if *offset >= data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "check flag")); }
        let has_check = data[*offset]; *offset += 1;
        let check = if has_check == 0 {
            None
        } else {
            if *offset + 2 > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "check len")); }
            let len = u16::from_le_bytes(data[*offset..*offset + 2].try_into().unwrap()) as usize; *offset += 2;
            if *offset + len > data.len() { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "check")); }
            let s = std::str::from_utf8(&data[*offset..*offset + len])
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("check: {}", e)))?.to_string();
            *offset += len;
            Some(s)
        };

        Ok(Self { name, col_type, nullable, default_value, auto_increment, primary_key, unique, foreign_key, check })
    }
}

#[derive(Debug, Clone)]
pub struct CheckRule {
    pub raw: String,
    pub expr: Expr,
}

impl CheckRule {
    /// 由表达式建 CHECK 规则
    pub fn from_expr(expr: Expr) -> Self {
        let raw = expr_to_sql(&expr);
        Self { raw, expr }
    }

    /// 由文本解析 CHECK 规则
    pub fn parse(raw: &str) -> std::io::Result<Self> {
        let expr = crate::sql::parser::parse_expression(raw).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid CHECK '{}': {}", raw, e),
            )
        })?;
        Ok(Self { raw: raw.to_string(), expr })
    }
}

/// 把一行摊成值数组
fn row_values(row: &Row, columns: &[Column]) -> std::io::Result<Vec<Value>> {
    let mut cursor = row.cursor_with_cols(columns.len())?;
    let mut out = Vec::with_capacity(columns.len());
    for col in columns {
        out.push(match &col.col_type {
            ColumnType::Int => match cursor.get_int_opt()? {
                Some(n) => Value::Int(n as i64),
                None => Value::Null,
            },
            ColumnType::Varchar(_) => match cursor.get_varchar_opt()? {
                Some(s) => Value::Str(s.to_string()),
                None => Value::Null,
            },
        });
    }
    Ok(out)
}

pub struct TypedRowBuilder<'a> {
    builder: RowBuilder,
    columns: &'a [Column],
    current_col: usize,
}

impl<'a> TypedRowBuilder<'a> {
    /// 绑定列定义建写行器
    pub fn new(columns: &'a [Column]) -> Self { Self { builder: RowBuilder::new(), columns, current_col: 0 } }

    /// 取当前列，越界报错
    fn current_column(&self) -> std::io::Result<&'a Column> {
        self.columns.get(self.current_col).ok_or_else(|| std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("too many values: table '{}' has {} columns", self.columns.first().map(|c| c.name.as_str()).unwrap_or(""), self.columns.len()),
        ))
    }

    /// 校验类型后写 INT
    pub fn put_int(mut self, value: u32) -> std::io::Result<Self> {
        let col = self.current_column()?;
        if col.col_type.is_int() {
            self.builder = self.builder.put_int(value);
            self.current_col += 1;
            Ok(self)
        } else {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("type mismatch: column '{}' is not INT", col.name)))
        }
    }

    /// 校验长度后写字符串
    pub fn put_varchar(mut self, value: &str) -> std::io::Result<Self> {
        let col = self.current_column()?.clone();
        if let ColumnType::Varchar(max_len) = col.col_type {
            if value.len() > max_len {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput,
                    format!("VARCHAR too long for column '{}': {} bytes, max is {}", col.name, value.len(), max_len)));
            }
            self.builder = self.builder.put_varchar(value)?;
            self.current_col += 1;
            Ok(self)
        } else {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("type mismatch: column '{}' is not VARCHAR", col.name)))
        }
    }

    /// 写空值，非空列拒绝
    pub fn put_null(mut self) -> std::io::Result<Self> {
        let col = self.current_column()?.clone();
        if !col.nullable {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Column '{}' is NOT NULL, cannot insert NULL", col.name),
            ));
        }
        self.builder = self.builder.put_null();
        self.current_col += 1;
        Ok(self)
    }

    /// 校验列数后成行
    pub fn build(self) -> std::io::Result<Row> {
        if self.current_col != self.columns.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Column count mismatch: got {}, expected {}", self.current_col, self.columns.len()),
            ));
        }
        Ok(self.builder.build())
    }
}

pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    #[allow(dead_code)]
    first_data_page: PageId,
    page_count: u32,
    record_count: u32,
    buffer_pool: Arc<BufferPool>,
    data_pages: Vec<PageId>,
    auto_increment_next: HashMap<String, u32>,
    checks: Vec<CheckRule>,
}

impl Table {
    /// 建表并初始化首页
    pub fn new(name: String, columns: Vec<Column>, first_data_page: PageId, buffer_pool: Arc<BufferPool>, checks: Vec<Expr>) -> std::io::Result<Self> {
        let page_ref = buffer_pool.fetch_page(first_data_page)?;
        {
            let mut page = page_ref.write().unwrap();
            PageHeader::new().write_to_page(&mut page);
        }

        let mut auto_increment_next = HashMap::new();
        for col in &columns {
            if col.auto_increment {
                auto_increment_next.insert(col.name.clone(), 1);
            }
        }

        Ok(Self {
            name, columns, first_data_page, page_count: 1, record_count: 0,
            buffer_pool, data_pages: vec![first_data_page],
            auto_increment_next,
            checks: checks.into_iter().map(CheckRule::from_expr).collect(),
        })
    }

    /// 从目录元数据还原表
    pub fn from_meta(meta: &crate::catalog::TableMeta, buffer_pool: Arc<BufferPool>) -> std::io::Result<Self> {
        let mut auto_increment_next = HashMap::new();
        for col in &meta.columns {
            if col.auto_increment {
                auto_increment_next.insert(col.name.clone(), meta.record_count + 1);
            }
        }

        let mut checks = Vec::with_capacity(meta.checks.len());
        for raw in &meta.checks {
            checks.push(CheckRule::parse(raw)?);
        }

        Ok(Self {
            name: meta.name.clone(),
            columns: meta.columns.clone(),
            first_data_page: meta.first_data_page,
            page_count: meta.page_count,
            record_count: meta.record_count,
            buffer_pool,
            data_pages: meta.data_pages.clone(),
            auto_increment_next,
            checks,
        })
    }

    /// 返回表级 CHECK 规则
    pub fn checks(&self) -> &[CheckRule] { &self.checks }

    /// 逐条校验 CHECK 约束
    pub(crate) fn check_constraints(&self, vals: &[Value]) -> std::io::Result<()> {
        if self.checks.is_empty() {
            return Ok(());
        }
        let col_names: Vec<String> = self.columns.iter().map(|c| c.name.clone()).collect();
        for rule in &self.checks {
            let tri = eval_expr(&rule.expr, &col_names, vals)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput,
                    format!("CHECK evaluation failed: {}", e)))?;
            if tri == Tri::False {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("CHECK constraint violated: {}", rule.raw),
                ));
            }
        }
        Ok(())
    }

    /// 改某列默认值
    pub fn alter_default(&mut self, column_name: &str, new_default: Option<DefaultVal>) -> std::io::Result<()> {
        let col = self.columns.iter_mut()
            .find(|c| c.name == column_name)
            .ok_or_else(|| std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Column '{}' not found", column_name),
            ))?;
        col.default_value = new_default;
        Ok(())
    }

    /// 改某列是否可空
    pub fn alter_nullable(&mut self, column_name: &str, nullable: bool) -> std::io::Result<()> {
        let col = self.columns.iter_mut()
            .find(|c| c.name == column_name)
            .ok_or_else(|| std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Column '{}' not found", column_name),
            ))?;
        col.nullable = nullable;
        Ok(())
    }

    /// 改列名并同步约束
    pub fn rename_column(&mut self, old_name: &str, new_name: &str) -> std::io::Result<()> {
        if old_name == new_name { return Ok(()); }

        if self.columns.iter().any(|c| c.name == new_name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("Column '{}' already exists", new_name),
            ));
        }

        let col = self.columns.iter_mut()
            .find(|c| c.name == old_name)
            .ok_or_else(|| std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Column '{}' not found", old_name),
            ))?;
        col.name = new_name.to_string();

        self.rename_in_checks(old_name, new_name);

        if let Some(next_id) = self.auto_increment_next.remove(old_name) {
            self.auto_increment_next.insert(new_name.to_string(), next_id);
        }

        Ok(())
    }

    /// 把约束里的旧列名换成新名
    fn rename_in_checks(&mut self, old: &str, new: &str) {
        /// 递归替换表达式里的列名
        fn walk(e: &mut Expr, old: &str, new: &str) {
            match e {
                Expr::Column(name) => {
                    if name == old { *name = new.to_string(); }
                }
                Expr::QualifiedColumn { col, .. } => {
                    if col == old { *col = new.to_string(); }
                }
                Expr::BinOp { left, right, .. } => { walk(left, old, new); walk(right, old, new); }
                Expr::And(a, b) | Expr::Or(a, b) => { walk(a, old, new); walk(b, old, new); }
                Expr::Not(a) => walk(a, old, new),
                Expr::Like { expr, .. } | Expr::IsNull { expr, .. } => walk(expr, old, new),
                Expr::Literal(_) | Expr::Aggregate { .. } => {}
            }
        }
        for rule in &mut self.checks {
            walk(&mut rule.expr, old, new);
            rule.raw = expr_to_sql(&rule.expr);
        }
    }

    /// 加一列
    pub fn add_column(&mut self, column: Column) -> std::io::Result<()> {
        if self.columns.iter().any(|c| c.name == column.name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("Column '{}' already exists", column.name),
            ));
        }

        if column.auto_increment {
            self.auto_increment_next.insert(column.name.clone(), 1);
        }

        self.columns.push(column);
        Ok(())
    }

    /// 删一列
    pub fn drop_column(&mut self, column_name: &str) -> std::io::Result<()> {
        let pos = self.columns.iter()
            .position(|c| c.name == column_name)
            .ok_or_else(|| std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Column '{}' not found", column_name),
            ))?;

        if self.columns.len() == 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Cannot drop the last column",
            ));
        }

        self.columns.remove(pos);
        self.auto_increment_next.remove(column_name);
        Ok(())
    }

    /// 返回列定义
    pub fn columns(&self) -> &[Column] { &self.columns }

    /// 建写行器
    pub fn new_row(&self) -> TypedRowBuilder<'_> { TypedRowBuilder::new(&self.columns) }

    /// 校验后插入一行
    pub fn insert_row(&mut self, row: Row, free_mgr: &mut FreePageManager, catalog: &mut crate::catalog::Catalog, txn_mgr: &Arc<Mutex<TransactionManager>>, txn: Option<TxnId>) -> std::io::Result<RowId> {
        let filled_row = self.fill_auto_increment(row)?;
        self.check_unique_constraints(&filled_row)?;
        let vals = row_values(&filled_row, &self.columns)?;
        self.check_constraints(&vals)?;
        let record = filled_row.to_record()?;

        self.insert_raw(&record, free_mgr, catalog, txn_mgr, txn)
    }

    /// 跳过游标上一格
    fn skip_one_col(cursor: &mut RowCursor, col: &Column) -> std::io::Result<()> {
        match &col.col_type {
            ColumnType::Int => { cursor.get_int_opt()?; }
            ColumnType::Varchar(_) => { cursor.get_varchar_opt()?; }
        }
        Ok(())
    }

    /// 给自增列发号
    fn fill_auto_increment(&mut self, row: Row) -> std::io::Result<Row> {
        let auto_cols: Vec<usize> = self.columns.iter().enumerate()
            .filter(|(_, c)| c.auto_increment).map(|(i, _)| i).collect();

        if auto_cols.is_empty() { return Ok(row); }

        let mut cursor = row.cursor_with_cols(self.columns.len())?;
        let mut builder = RowBuilder::new();

        for (i, col) in self.columns.iter().enumerate() {
            if auto_cols.contains(&i) {
                Self::skip_one_col(&mut cursor, col)?;

                let next_id = self.auto_increment_next.entry(col.name.clone()).or_insert(1);
                builder = builder.put_int(*next_id);
                *next_id += 1;
            } else {
                match &col.col_type {
                    ColumnType::Int => {
                        builder = match cursor.get_int_opt()? {
                            Some(v) => builder.put_int(v),
                            None => builder.put_null(),
                        };
                    }
                    ColumnType::Varchar(_) => {
                        builder = match cursor.get_varchar_opt()? {
                            Some(s) => builder.put_varchar(s)?,
                            None => builder.put_null(),
                        };
                    }
                }
            }
        }

        Ok(builder.build())
    }

    /// 查主键与唯一列是否撞
    fn check_unique_constraints(&self, new_row: &Row) -> std::io::Result<()> {
        let unique_cols: Vec<usize> = self.columns.iter().enumerate()
            .filter(|(_, col)| col.primary_key || col.unique).map(|(i, _)| i).collect();

        if unique_cols.is_empty() { return Ok(()); }
        let new_values = self.extract_column_values(new_row, &unique_cols)?;

        let mut occupied: Vec<Vec<Vec<u8>>> = vec![Vec::new(); unique_cols.len()];
        for (_, existing_record) in self.scan_all()? {
            let existing_row = Row::from_record(&existing_record);
            let existing_values = self.extract_column_values(&existing_row, &unique_cols)?;
            for (pos, v) in existing_values.into_iter().enumerate() {
                if let Some(bytes) = v { occupied[pos].push(bytes); }
            }
        }

        for (pos, &col_idx) in unique_cols.iter().enumerate() {
            if let Some(new_val) = &new_values[pos] {
                if occupied[pos].iter().any(|e| e == new_val) {
                    let col = &self.columns[col_idx];
                    let kind = if col.primary_key { "PRIMARY KEY" } else { "UNIQUE" };
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("Duplicate value for {} column '{}'", kind, col.name),
                    ));
                }
            }
        }
        Ok(())
    }

    /// 取指定列的字节
    fn extract_column_values(&self, row: &Row, col_indices: &[usize]) -> std::io::Result<Vec<Option<Vec<u8>>>> {
        let mut values = Vec::new();
        let mut cursor = row.cursor_with_cols(self.columns.len())?;
        let mut current_col = 0;

        for &target_col in col_indices {
            while current_col < target_col {
                Self::skip_one_col(&mut cursor, &self.columns[current_col])?;
                current_col += 1;
            }
            let value = match &self.columns[target_col].col_type {
                ColumnType::Int => cursor.get_int_opt()?.map(|v| v.to_le_bytes().to_vec()),
                ColumnType::Varchar(_) => cursor.get_varchar_opt()?.map(|s| s.as_bytes().to_vec()),
            };
            values.push(value);
            current_col += 1;
        }
        Ok(values)
    }

    /// 语句收尾提交或续链
    fn finish_stmt(txn_mgr: &Arc<Mutex<TransactionManager>>, txn_id: TxnId, lsn: Lsn, auto_commit: bool) {
        let mut tm = txn_mgr.lock().unwrap();
        if auto_commit {
            tm.commit(txn_id);
        } else {
            tm.set_last_lsn(txn_id, lsn);
        }
    }

    /// 不做校验直接落盘
    pub fn insert_raw(&mut self, record: &Record, free_mgr: &mut FreePageManager, catalog: &mut crate::catalog::Catalog, txn_mgr: &Arc<Mutex<TransactionManager>>, txn: Option<TxnId>) -> std::io::Result<RowId> {
        let (txn_id, start_lsn, auto_commit) = match txn {
            Some(id) => (id, txn_mgr.lock().unwrap().last_lsn(id), false),
            None => {
                let (id, lsn) = txn_mgr.lock().unwrap().begin();
                (id, lsn, true)
            }
        };
        let mut wal = page_ops::WalContext::with_txn(self.buffer_pool.log_manager().clone(), txn_id, start_lsn);

        let last_page = *self.data_pages.last().unwrap();
        let page_ref = self.buffer_pool.fetch_page(last_page)?;
        if let Some(slot) = page_ops::insert_record(&mut page_ref.write().unwrap(), record, &mut wal) {
            self.record_count += 1;
            catalog.set_record_count(&self.name, self.record_count);
            Self::finish_stmt(txn_mgr, txn_id, wal.last_lsn(), auto_commit);
            return Ok(RowId::new(last_page, slot));
        }

        let new_page_id = free_mgr.find_free_page().unwrap();
        free_mgr.mark_used(new_page_id);

        let new_page_ref = self.buffer_pool.fetch_page(new_page_id)?;
        {
            let mut page = new_page_ref.write().unwrap();
            PageHeader::new().write_to_page(&mut page);
            if let Some(slot) = page_ops::insert_record(&mut page, record, &mut wal) {
                self.record_count += 1;
                self.page_count += 1;
                self.data_pages.push(new_page_id);
                catalog.update_table_meta(&self.name, self.page_count, self.record_count, self.data_pages.clone(), free_mgr)?;
                Self::finish_stmt(txn_mgr, txn_id, wal.last_lsn(), auto_commit);
                return Ok(RowId::new(new_page_id, slot));
            }
        }

        if auto_commit {
            txn_mgr.lock().unwrap().abort(txn_id);
        } else {
            txn_mgr.lock().unwrap().set_last_lsn(txn_id, wal.last_lsn());
        }
        Err(std::io::Error::new(std::io::ErrorKind::Other, "Insert failed"))
    }
    /// 按行标识读一行
    pub fn read(&self, row_id: RowId) -> std::io::Result<Record> {
        page_ops::read_record(&self.buffer_pool.fetch_page(row_id.page_id)?.read().unwrap(), row_id.slot_id)
    }

    /// 删一行并收尾事务
    pub fn delete(&mut self, row_id: RowId, txn_mgr: &Arc<Mutex<TransactionManager>>, txn: Option<TxnId>) -> std::io::Result<()> {
        let (txn_id, start_lsn, auto_commit) = match txn {
            Some(id) => (id, txn_mgr.lock().unwrap().last_lsn(id), false),
            None => {
                let (id, lsn) = txn_mgr.lock().unwrap().begin();
                (id, lsn, true)
            }
        };
        let mut wal = page_ops::WalContext::with_txn(self.buffer_pool.log_manager().clone(), txn_id, start_lsn);

        let result = page_ops::delete_record(
            &mut self.buffer_pool.fetch_page(row_id.page_id)?.write().unwrap(),
            row_id.slot_id,
            &mut wal,
        );
        match result {
            Ok(()) => {
                self.record_count = self.record_count.saturating_sub(1);
                Self::finish_stmt(txn_mgr, txn_id, wal.last_lsn(), auto_commit);
                Ok(())
            }
            Err(e) => {
                if auto_commit {
                    txn_mgr.lock().unwrap().abort(txn_id);
                } else {
                    txn_mgr.lock().unwrap().set_last_lsn(txn_id, wal.last_lsn());
                }
                Err(e)
            }
        }
    }

    /// 变短则原地改，变长返回 false
    pub fn try_update_in_place(
        &mut self,
        row_id: RowId,
        row: &Row,
        txn_mgr: &Arc<Mutex<TransactionManager>>,
        txn: Option<TxnId>,
    ) -> std::io::Result<bool> {
        let record = row.to_record()?;

        let old_len = self.read(row_id)?.data().len();
        if record.data().len() > old_len {
            return Ok(false);
        }

        let (txn_id, start_lsn, auto_commit) = match txn {
            Some(id) => (id, txn_mgr.lock().unwrap().last_lsn(id), false),
            None => {
                let (id, lsn) = txn_mgr.lock().unwrap().begin();
                (id, lsn, true)
            }
        };
        let mut wal = page_ops::WalContext::with_txn(self.buffer_pool.log_manager().clone(), txn_id, start_lsn);

        let result = page_ops::update_record(
            &mut self.buffer_pool.fetch_page(row_id.page_id)?.write().unwrap(),
            row_id.slot_id,
            &record,
            &mut wal,
        );
        match result {
            Ok(true) => {
                Self::finish_stmt(txn_mgr, txn_id, wal.last_lsn(), auto_commit);
                Ok(true)
            }
            Ok(false) => {
                Self::finish_stmt(txn_mgr, txn_id, wal.last_lsn(), auto_commit);
                Ok(false)
            }
            Err(e) => {
                if auto_commit {
                    txn_mgr.lock().unwrap().abort(txn_id);
                } else {
                    txn_mgr.lock().unwrap().set_last_lsn(txn_id, wal.last_lsn());
                }
                Err(e)
            }
        }
    }

    /// 扫出全表记录
    pub fn scan_all(&self) -> std::io::Result<Vec<(RowId, Record)>> {
        let mut results = Vec::new();
        for &page_id in &self.data_pages {
            for (slot_id, record) in page_ops::scan_page(&self.buffer_pool.fetch_page(page_id)?.read().unwrap()) {
                results.push((RowId::new(page_id, slot_id), record));
            }
        }
        Ok(results)
    }

    /// 返回行数
    pub fn record_count(&self) -> u32 { self.record_count }
    /// 返回页数
    pub fn page_count(&self) -> u32 { self.page_count }
    /// 返回数据页列表
    pub fn data_pages(&self) -> &[PageId] { &self.data_pages }
}

impl std::fmt::Display for Table {
    /// 显示表名与规模
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let col_names: Vec<&str> = self.columns.iter().map(|c| c.name.as_str()).collect();
        write!(f, "Table '{}' [{}] pages={}, records={}", self.name, col_names.join(", "), self.page_count, self.record_count)
    }
}
