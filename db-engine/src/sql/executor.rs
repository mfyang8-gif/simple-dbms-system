use crate::database::Database;
use crate::record::Record;
use crate::row::Row;
use crate::sql::ast::*;
use crate::table::Table;
use crate::table::{Column, ColumnType, DefaultVal};
use crate::types::RowId;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
#[derive(Debug)]
pub enum ResultSet {
    Rows { columns: Vec<String>, rows: Vec<Vec<Option<String>>> },
    Affected(usize),
    Ok,
}

pub struct Session {
    pub txn_id: Option<u64>,
    pub user: Option<String>,
    pub peer_is_local: bool,
    pub current_db: Option<String>,
    pub pending_drop_db: Option<String>,
    /// 置位表示这条语句要求列出所有数据库，由服务器层用 DbRegistry 填写结果
    pub pending_show_databases: bool,
}

/// AST 列定义转成列对象
fn ast_col_to_column(def: ColumnDef) -> Column {
    let base = match def.data_type {
        DataType::Int => Column::int(&def.name),
        DataType::Varchar(n) => Column::varchar(&def.name, n),
    };
    let mut c = base;
    if def.primary_key { c = c.primary_key(); }
    if def.not_null    { c = c.not_null(); }
    if def.unique      { c = c.unique(); }
    if let Some(lit) = def.default {
        c = match lit {
            LitValue::Number(n) => c.default_int(n as u32),
            LitValue::Str(s) => c.default_varchar(&s),
            LitValue::Null => c,
        };
    }
    c
}
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Int(i64),
    Str(String),
    Null,
}

impl Value {
    /// 转成人类可读文本
    fn to_string_readable(&self) -> String {
        match self {
            Value::Int(n) => n.to_string(),
            Value::Str(s) => s.clone(),
            Value::Null => "NULL".to_string(),
        }
    }

    /// 转成输出格，NULL 映射为 None
    fn to_cell(&self) -> Option<String> {
        match self {
            Value::Int(n) => Some(n.to_string()),
            Value::Str(s) => Some(s.clone()),
            Value::Null => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Tri {
    True,
    False,
    Unknown,
}

impl Tri {
    /// 三值逻辑的 AND 运算
    fn and(self, other: Self) -> Self {
        use Tri::*;
        match (self, other) {
            (False, _) | (_, False) => False,
            (Unknown, _) | (_, Unknown) => Unknown,
            (True, True) => True,
        }
    }

    /// 三值逻辑的 OR 运算
    fn or(self, other: Self) -> Self {
        use Tri::*;
        match (self, other) {
            (True, _) | (_, True) => True,
            (Unknown, _) | (_, Unknown) => Unknown,
            (False, False) => False,
        }
    }

    /// 三值逻辑的 NOT 运算
    fn not(self) -> Self {
        match self {
            Tri::True => Tri::False,
            Tri::False => Tri::True,
            Tri::Unknown => Tri::Unknown,
        }
    }
}

/// 按表结构把记录解析成值列表
fn decode_row(table: &Table, record: &Record) -> Result<Vec<Value>, String> {
    let row = Row::from_record(record);
    let mut cursor = row.cursor_with_cols(table.columns.len())
        .map_err(|e| format!("decode row: {}", e))?;
    let mut vals = Vec::new();
    for col in &table.columns {
        let v = match &col.col_type {
            ColumnType::Int => match cursor.get_int_opt() {
                Ok(Some(n)) => Value::Int(n as i64),
                Ok(None) => Value::Null,
                Err(e) => return Err(format!("decode col '{}': {}", col.name, e)),
            },
            ColumnType::Varchar(_) => match cursor.get_varchar_opt() {
                Ok(Some(s)) => Value::Str(s.to_string()),
                Ok(None) => Value::Null,
                Err(e) => return Err(format!("decode col '{}': {}", col.name, e)),
            },
        };
        vals.push(v);
    }
    Ok(vals)
}
/// 执行建表并登记约束
fn execute_create_table(name: String, columns: Vec<ColumnDef>, checks: Vec<Expr>, db: &mut Database) -> Result<ResultSet, String> {
    if load_view(db, &name)?.is_some() {
        return Err(format!("'{}' is a view, use DROP VIEW", name));
    }
    let real_cols: Vec<Column> = columns.into_iter().map(ast_col_to_column).collect();
    for cond in &checks {
        let mut refs: Vec<String> = Vec::new();
        collect_check_columns(cond, &mut refs);
        for col in refs {
            if !real_cols.iter().any(|c| c.name == col) {
                return Err(format!("CHECK references unknown column '{}'", col));
            }
        }
    }
    db.create_table(&name, real_cols, checks)
        .map_err(|e| format!("create_table failed: {}", e))?;
    Ok(ResultSet::Ok)
}

/// 收集 CHECK 表达式引用的列名
fn collect_check_columns(e: &Expr, out: &mut Vec<String>) {
    match e {
        Expr::Column(name) => out.push(name.clone()),
        Expr::QualifiedColumn { col, .. } => out.push(col.clone()),
        Expr::Literal(_) | Expr::Aggregate { .. } => {}
        Expr::BinOp { left, right, .. } => {
            collect_check_columns(left, out);
            collect_check_columns(right, out);
        }
        Expr::And(a, b) | Expr::Or(a, b) => {
            collect_check_columns(a, out);
            collect_check_columns(b, out);
        }
        Expr::Not(a) => collect_check_columns(a, out),
        Expr::Like { expr, .. } | Expr::IsNull { expr, .. } => collect_check_columns(expr, out),
    }
}

impl Session {
    /// 建一个空会话
    pub fn new() -> Self {
        Self { txn_id: None, user: None, peer_is_local: true, current_db: None, pending_drop_db: None, pending_show_databases: false }
    }
}
const USERS_TABLE: &str = "__minidb_users";
const PRIVS_TABLE: &str = "__minidb_privs";
const VIEWS_TABLE: &str = "__minidb_views";
pub const INTERNAL_PREFIX: &str = "__minidb_";
/// 计算口令的哈希值
fn hash_password(plain: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in plain.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:016x}", hash)
}

/// 确保用户表存在
fn ensure_users_table(db: &mut Database) -> Result<(), String> {
    if db.get_table_meta(USERS_TABLE).is_none() {
        db.create_table(USERS_TABLE, vec![
            Column::varchar("username", 64).primary_key(),
            Column::varchar("pwd_hash", 64).not_null(),
            Column::int("is_admin").not_null(),
        ], Vec::new()).map_err(|e| format!("create {}: {}", USERS_TABLE, e))?;
    }
    Ok(())
}

/// 确保权限表存在
fn ensure_privs_table(db: &mut Database) -> Result<(), String> {
    if db.get_table_meta(PRIVS_TABLE).is_none() {
        db.create_table(PRIVS_TABLE, vec![
            Column::varchar("grant_key", 200).primary_key(),
            Column::varchar("username", 64).not_null(),
            Column::varchar("table_name", 64).not_null(),
            Column::varchar("priv_name", 8).not_null(),
        ], Vec::new()).map_err(|e| format!("create {}: {}", PRIVS_TABLE, e))?;
    }
    Ok(())
}
/// 确保视图表存在
fn ensure_views_table(db: &mut Database) -> Result<(), String> {
    if db.get_table_meta(VIEWS_TABLE).is_none() {
        db.create_table(VIEWS_TABLE, vec![
            Column::varchar("view_name", 64).primary_key(),
            Column::varchar("definition", 512).not_null(),
            Column::varchar("base_tables", 200).not_null(),
            Column::varchar("columns", 400).not_null(),
        ], Vec::new()).map_err(|e| format!("create {}: {}", VIEWS_TABLE, e))?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ViewMeta {
    definition: String,
    base_tables: Vec<String>,
    columns: Vec<String>,
}

/// 按逗号切分并去空白
fn split_list(s: &str) -> Vec<String> {
    s.split(',').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect()
}

/// 按名字读出视图定义
fn load_view(db: &Database, name: &str) -> Result<Option<ViewMeta>, String> {
    if db.get_table_meta(VIEWS_TABLE).is_none() {
        return Ok(None);
    }
    let t = db.open_table(VIEWS_TABLE).map_err(|e| e.to_string())?;
    for (_, rec) in t.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&t, &rec)?;
        let (n, def, bases, cols) = match (vals.first(), vals.get(1), vals.get(2), vals.get(3)) {
            (Some(Value::Str(n)), Some(Value::Str(d)), Some(Value::Str(b)), Some(Value::Str(c))) => (n, d, b, c),
            _ => continue,
        };
        if n == name {
            return Ok(Some(ViewMeta {
                definition: def.clone(),
                base_tables: split_list(bases),
                columns: split_list(cols),
            }));
        }
    }
    Ok(None)
}

/// 执行建用户语句
fn execute_create_user(
    name: String,
    password: String,
    accounts: &mut Database,
    privs_db: Option<&mut Database>,
    session: &mut Session,
) -> Result<ResultSet, String> {
    ensure_users_table(accounts)?;

    let mut users = accounts
        .open_table(USERS_TABLE)
        .map_err(|e| format!("open {}: {}", USERS_TABLE, e))?;

    let is_first = users.scan_all().map_err(|e| e.to_string())?.is_empty();
    let is_admin = if is_first { 1 } else { 0 };

    let hash = hash_password(&password);
    let row = users
        .new_row()
        .put_varchar(&name).map_err(|e| e.to_string())?
        .put_varchar(&hash).map_err(|e| e.to_string())?
        .put_int(is_admin).map_err(|e| e.to_string())?
        .build().map_err(|e| e.to_string())?;

    accounts.insert_in_txn(&mut users, row, session.txn_id)
        .map_err(|e| format!("create user failed: {}", e))?;
    let pdb = match privs_db { Some(p) => p, None => accounts };
    cleanup_privs_of(pdb, &name, session)?;
    Ok(ResultSet::Ok)
}
/// 清理某用户残留的授权
fn cleanup_privs_of(db: &mut Database, user: &str, session: &mut Session) -> Result<usize, String> {
    if db.get_table_meta(PRIVS_TABLE).is_none() {
        return Ok(0);
    }
    let mut t = db.open_table(PRIVS_TABLE).map_err(|e| e.to_string())?;

    let mut doomed: Vec<RowId> = Vec::new();
    for (rid, rec) in t.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&t, &rec)?;
        if let Some(Value::Str(u)) = vals.get(1) {
            if u == user {
                doomed.push(rid);
            }
        }
    }

    let n = doomed.len();
    for rid in doomed {
        t.delete(rid, db.txn_mgr(), session.txn_id)
            .map_err(|e| format!("cleanup privilege failed: {}", e))?;
    }
    Ok(n)
}

/// 执行删用户并清权限
fn execute_drop_user(
    name: String,
    accounts: &mut Database,
    privs_db: Option<&mut Database>,
    session: &mut Session,
) -> Result<ResultSet, String> {
    if accounts.get_table_meta(USERS_TABLE).is_none() {
        return Err(format!("user '{}' does not exist", name));
    }
    let mut users = accounts.open_table(USERS_TABLE).map_err(|e| e.to_string())?;

    let mut doomed: Option<RowId> = None;
    let mut admin_count = 0usize;
    let mut target_is_admin = false;
    for (rid, rec) in users.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&users, &rec)?;
        let (u, adm) = match (vals.first(), vals.get(2)) {
            (Some(Value::Str(u)), Some(Value::Int(a))) => (u, *a != 0),
            _ => continue,
        };
        if adm { admin_count += 1; }
        if u == &name {
            doomed = Some(rid);
            target_is_admin = adm;
        }
    }

    let rid = doomed.ok_or_else(|| format!("user '{}' does not exist", name))?;

    if session.user.as_deref() == Some(name.as_str()) {
        return Err("cannot drop the user you are logged in as".into());
    }
    if target_is_admin && admin_count <= 1 {
        return Err("cannot drop the last admin".into());
    }

    users.delete(rid, accounts.txn_mgr(), session.txn_id)
        .map_err(|e| format!("drop user failed: {}", e))?;

    let pdb = match privs_db { Some(p) => p, None => accounts };
    cleanup_privs_of(pdb, &name, session)?;

    Ok(ResultSet::Ok)
}
/// 执行登录并校验口令
fn execute_login(
    name: String,
    password: String,
    accounts: &Database,
    session: &mut Session,
) -> Result<ResultSet, String> {
    if session.txn_id.is_some() {
        return Err("LOGIN is not allowed inside a transaction".into());
    }

    if accounts.get_table_meta(USERS_TABLE).is_none() {
        return Err("invalid username or password".into());
    }

    let users = accounts
        .open_table(USERS_TABLE)
        .map_err(|e| format!("open {}: {}", USERS_TABLE, e))?;

    let want = hash_password(&password);
    for (_, record) in users.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&users, &record)?;
        let (u, h) = match (vals.first(), vals.get(1)) {
            (Some(Value::Str(u)), Some(Value::Str(h))) => (u, h),
            _ => continue,
        };
        if u == &name {
            if h != &want {
                return Err("invalid username or password".into());
            }
            session.user = Some(name);
            return Ok(ResultSet::Ok);
        }
    }

    Err("invalid username or password".into())
}

/// 取权限的 SQL 名称
fn priv_name(p: Priv) -> &'static str {
    match p {
        Priv::Select => "SELECT",
        Priv::Insert => "INSERT",
        Priv::Update => "UPDATE",
        Priv::Delete => "DELETE",
    }
}

/// 拼出授权的唯一键
fn grant_key(user: &str, table: &str, p: Priv) -> String {
    format!("{}|{}|{}", user, table, priv_name(p))
}

/// 判断用户是否存在
fn user_exists(db: &Database, user: &str) -> Result<bool, String> {
    if db.get_table_meta(USERS_TABLE).is_none() {
        return Ok(false);
    }
    let t = db.open_table(USERS_TABLE).map_err(|e| e.to_string())?;
    for (_, rec) in t.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&t, &rec)?;
        if let Some(Value::Str(u)) = vals.first() {
            if u.as_str() == user {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// 执行授权语句
fn execute_grant(
    privs: Vec<Priv>,
    table: String,
    user: String,
    db: &mut Database,
    accounts: Option<&Database>,
    session: &mut Session,
) -> Result<ResultSet, String> {
    ensure_privs_table(db)?;

    if db.get_table_meta(&table).is_none() {
        match load_view(db, &table)? {
            None => return Err(format!("table '{}' does not exist", table)),
            Some(_) => {
                if privs.iter().any(|p| *p != Priv::Select) {
                    return Err(format!(
                        "view '{}' is read-only; only SELECT can be granted",
                        table
                    ));
                }
            }
        }
    }

    let user_ok = match accounts {
        Some(a) => user_exists(a, &user)?,
        None => user_exists(db, &user)?,
    };
    if !user_ok {
        return Err(format!("user '{}' does not exist", user));
    }
    let mut privs_tbl = db
        .open_table(PRIVS_TABLE)
        .map_err(|e| format!("open {}: {}", PRIVS_TABLE, e))?;

    let mut existing: HashSet<String> = HashSet::new();
    for (_, rec) in privs_tbl.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&privs_tbl, &rec)?;
        if let Some(Value::Str(k)) = vals.first() {
            existing.insert(k.clone());
        }
    }

    let mut inserted = 0usize;
    for p in privs {
        let key = grant_key(&user, &table, p);
        if !existing.insert(key.clone()) {
            continue;
        }
        let row = privs_tbl
            .new_row()
            .put_varchar(&key).map_err(|e| e.to_string())?
            .put_varchar(&user).map_err(|e| e.to_string())?
            .put_varchar(&table).map_err(|e| e.to_string())?
            .put_varchar(priv_name(p)).map_err(|e| e.to_string())?
            .build().map_err(|e| e.to_string())?;

        db.insert_in_txn(&mut privs_tbl, row, session.txn_id)
            .map_err(|e| format!("grant failed: {}", e))?;
        inserted += 1;
    }

    Ok(ResultSet::Affected(inserted))
}

/// 执行收权语句
fn execute_revoke(
    privs: Vec<Priv>,
    table: String,
    user: String,
    db: &mut Database,
    session: &mut Session,
) -> Result<ResultSet, String> {
    if db.get_table_meta(PRIVS_TABLE).is_none() {
        return Ok(ResultSet::Affected(0));
    }

    let mut privs_tbl = db
        .open_table(PRIVS_TABLE)
        .map_err(|e| format!("open {}: {}", PRIVS_TABLE, e))?;

    let targets: HashSet<String> = privs.iter().map(|p| grant_key(&user, &table, *p)).collect();

    let mut doomed: Vec<RowId> = Vec::new();
    for (rid, rec) in privs_tbl.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&privs_tbl, &rec)?;
        if let Some(Value::Str(k)) = vals.first() {
            if targets.contains(k) {
                doomed.push(rid);
            }
        }
    }

    let removed = doomed.len();
    for rid in doomed {
        privs_tbl
            .delete(rid, db.txn_mgr(), session.txn_id)
            .map_err(|e| format!("revoke failed: {}", e))?;
    }
    Ok(ResultSet::Affected(removed))
}

/// 算出数据文件与日志文件路径
fn sibling_paths(db: &Database, name: &str) -> Result<(String, String), String> {
    let dir = std::path::Path::new(db.db_path())
        .parent()
        .ok_or("cannot determine database directory")?;
    let db_file = dir.join(format!("{}.db", name));
    let log_file = dir.join(format!("{}.log", name));
    let db_file = db_file.to_str().ok_or("invalid database path")?;
    let log_file = log_file.to_str().ok_or("invalid database path")?;
    Ok((db_file.to_string(), log_file.to_string()))
}

/// 执行建库语句
fn execute_create_database(name: String, db: &Database) -> Result<ResultSet, String> {
    if name.starts_with(INTERNAL_PREFIX) {
        return Err(format!("database name '{}' is reserved", name));
    }
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err(format!("invalid database name '{}'", name));
    }

    let (db_file, log_file) = sibling_paths(db, &name)?;

    if std::path::Path::new(&db_file).exists() {
        return Err(format!("database '{}' already exists", name));
    }

    let mut new_db = Database::open_at(&db_file, &log_file)
        .map_err(|e| format!("create database '{}': {}", name, e))?;
    new_db.shutdown()
        .map_err(|e| format!("close new database '{}': {}", name, e))?;

    Ok(ResultSet::Ok)
}

/// 切换当前数据库
fn execute_use(name: String, db: &Database, session: &mut Session) -> Result<ResultSet, String> {
    if session.txn_id.is_some() {
        return Err("USE is not allowed inside a transaction".into());
    }
    let (db_file, _log_file) = sibling_paths(db, &name)?;

    if !std::path::Path::new(&db_file).exists() {
        return Err(format!("database '{}' does not exist", name));
    }

    session.current_db = Some(name);
    Ok(ResultSet::Ok)
}
/// 登记删库意图
fn execute_drop_database(name: String, session: &mut Session) -> Result<ResultSet, String> {
    if session.txn_id.is_some() {
        return Err("DROP DATABASE is not allowed inside a transaction".into());
    }
    if session.current_db.as_deref() == Some(name.as_str()) {
        return Err("cannot drop the database you are using; USE another database first".into());
    }
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err(format!("invalid database name '{}'", name));
    }
    if name.starts_with(INTERNAL_PREFIX) {
        return Err(format!("database name '{}' is reserved", name));
    }

    session.pending_drop_db = Some(name);
    Ok(ResultSet::Ok)
}

/// 统计用户数量
fn user_count(db: &Database) -> Result<usize, String> {
    if db.get_table_meta(USERS_TABLE).is_none() {
        return Ok(0);
    }
    let t = db.open_table(USERS_TABLE).map_err(|e| e.to_string())?;
    Ok(t.scan_all().map_err(|e| e.to_string())?.len())
}

/// 判断是否为管理员
fn is_admin(db: &Database, user: &str) -> Result<bool, String> {
    if db.get_table_meta(USERS_TABLE).is_none() {
        return Ok(false);
    }
    let t = db.open_table(USERS_TABLE).map_err(|e| e.to_string())?;
    for (_, rec) in t.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&t, &rec)?;
        if let (Some(Value::Str(u)), Some(Value::Int(a))) = (vals.first(), vals.get(2)) {
            if u.as_str() == user {
                return Ok(*a != 0);
            }
        }
    }
    Ok(false)
}

/// 判断用户对表是否具备权限
fn has_priv(db: &Database, user: &str, table: &str, p: Priv) -> Result<bool, String> {
    if db.get_table_meta(PRIVS_TABLE).is_none() {
        return Ok(false);
    }
    let t = db.open_table(PRIVS_TABLE).map_err(|e| e.to_string())?;
    let key = grant_key(user, table, p);
    for (_, rec) in t.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&t, &rec)?;
        if let Some(Value::Str(k)) = vals.first() {
            if k == &key {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// 校验当前会话对语句的权限
fn authorize(
    stmt: &Statement,
    db: &Database,
    accounts: Option<&Database>,
    session: &Session,
    view_target: Option<&str>,
) -> Result<(), String> {
    let acc: &Database = accounts.unwrap_or(db);
    let need: Option<Priv> = match stmt {
        Statement::Login { .. }
        | Statement::Use { .. }
        | Statement::Begin | Statement::Commit | Statement::Rollback => return Ok(()),
        Statement::Select { .. } => Some(Priv::Select),
        Statement::Insert { .. } => Some(Priv::Insert),
        Statement::Update { .. } => Some(Priv::Update),
        Statement::Delete { .. } => Some(Priv::Delete),
        Statement::CreateTable { .. } | Statement::DropTable { .. }
        | Statement::CreateUser { .. } | Statement::DropUser { .. }
        | Statement::Grant { .. } | Statement::Revoke { .. }
        | Statement::CreateDatabase { .. }
        | Statement::DropDatabase { .. } => None,
        | Statement::CreateView { .. }
        | Statement::DropView { .. } => None,
        Statement::ShowTables => None,
        Statement::ShowDatabases => None,
        Statement::DescribeTable { .. } => Some(Priv::Select),
        Statement::TruncateTable { .. } => Some(Priv::Delete),
        Statement::AlterTable { .. } => None,
    };

    let touched: Option<&str> = match stmt {
        Statement::Select { table, .. } | Statement::Insert { table, .. }
        | Statement::Update { table, .. } | Statement::Delete { table, .. }
        | Statement::Grant { table, .. } | Statement::Revoke { table, .. } => Some(table),
        Statement::CreateTable { name, .. } => Some(name),
        Statement::DropTable { name } => Some(name),
        Statement::CreateUser { .. } | Statement::DropUser { .. } | Statement::Login { .. }
        | Statement::Begin | Statement::Commit | Statement::Rollback
        | Statement::CreateView { .. } | Statement::DropView { .. } => None,
        | Statement::DropDatabase { .. } => None,
        | Statement::CreateDatabase { .. } | Statement::Use { .. } => None,
        Statement::ShowTables => None,
        Statement::ShowDatabases => None,
        Statement::DescribeTable { name } => Some(name),
        Statement::TruncateTable { name } => Some(name),
        Statement::AlterTable { table, .. } => Some(table),
    };

    if user_count(acc)? == 0 {
        if session.peer_is_local {
            return Ok(());
        }
        return Err("database has no users yet; bootstrap must come from localhost".into());
    }

    let user = match &session.user {
        Some(u) => u,
        None => return Err("please LOGIN first".into()),
    };

    let admin = is_admin(acc, user)?;

    if let Some(t) = touched {
        if t.starts_with(INTERNAL_PREFIX) {
            if admin && need == Some(Priv::Select) {
                return Ok(());
            }
            return Err(format!("cannot access internal table '{}' directly", t));
        }
    }

    if admin {
        return Ok(());
    }

    if let (Some(v), Some(p)) = (view_target, need) {
        if has_priv(db, user, v, p)? {
            return Ok(());
        }
    }

    match (touched, need) {
        (Some(t), Some(p)) => {
            if has_priv(db, user, t, p)? {
                Ok(())
            } else {
                Err(format!("permission denied: {} on table '{}'", priv_name(p), t))
            }
        }
        (_, None) => Err("permission denied: admin required".to_string()),
        (None, Some(_)) => Err("permission denied".to_string()),
    }
}
/// 把语句里的视图展开成查询
fn expand_views(stmt: Statement, db: &Database) -> Result<(Statement, Option<String>), String> {
    let write_target = match &stmt {
        Statement::Insert { table, .. }
        | Statement::Update { table, .. }
        | Statement::Delete { table, .. } => Some(table.clone()),
        _ => None,
    };
    if let Some(t) = write_target {
        if load_view(db, &t)?.is_some() {
            return Err(format!("view '{}' is read-only", t));
        }
        return Ok((stmt, None));
    }

    let target = match &stmt {
        Statement::Select { table, .. } => table.clone(),
        _ => return Ok((stmt, None)),
    };
    if db.get_table_meta(&target).is_some() {
        return Ok((stmt, None));
    }
    let Some(meta) = load_view(db, &target)? else {
        return Ok((stmt, None));
    };

    let Statement::Select {
        distinct, columns, table: _, joins, filter, group_by, having, order_by, limit,
    } = stmt else {
        unreachable!("上面已经确认是 Select")
    };

    let def = {
        let tokens = crate::sql::lexer::Lexer::new(&meta.definition)
            .tokenize()
            .map_err(|e| format!("view '{}' has invalid definition: {}", target, e))?;
        crate::sql::parser::Parser::new(tokens)
            .parse()
            .map_err(|e| format!("view '{}' has invalid definition: {}", target, e))?
    };
    let Statement::Select {
        columns: inner_cols, table: inner_table, filter: inner_filter, ..
    } = def else {
        return Err(format!("view '{}' has invalid definition", target));
    };

    if db.get_table_meta(&inner_table).is_none() {
        return Err(format!(
            "view '{}' is invalid: base table '{}' not found",
            target, inner_table
        ));
    }

    if !joins.is_empty() {
        return Err(format!("view '{}' cannot be used in JOIN", target));
    }

    let mut out_cols: Vec<SelectItem> = Vec::new();
    for c in columns {
        match c {
            SelectItem::Star => {
                for ic in &inner_cols {
                    if matches!(ic, SelectItem::Star) {
                        return Err(format!("view '{}' has an unresolved '*'", target));
                    }
                    out_cols.push(ic.clone());
                }
            }
            SelectItem::TableColumn { table: t, col } if t == target => {
                out_cols.push(SelectItem::Column(col));
            }
            other => out_cols.push(other),
        }
    }

    let view_cols: HashSet<&str> = meta.columns.iter().map(|s| s.as_str()).collect();
    for c in &out_cols {
        let name = match c {
            SelectItem::Column(n) => n.as_str(),
            SelectItem::TableColumn { col, .. } => col.as_str(),
            SelectItem::Aggregate { column, .. } => column.as_str(),
            SelectItem::Star => continue,
        };
        if !view_cols.contains(name) {
            return Err(format!("column '{}' not found in view '{}'", name, target));
        }
    }

    let merged_filter = match (inner_filter, filter) {
        (Some(a), Some(b)) => Some(Expr::And(Box::new(a), Box::new(b))),
        (Some(a), None) => Some(a),
        (None, b) => b,
    };

    Ok((
        Statement::Select {
            distinct,
            columns: out_cols,
            table: inner_table,
            joins: vec![],
            filter: merged_filter,
            group_by,
            having,
            order_by,
            limit,
        },
        Some(target),
    ))
}

/// 按语句类型分发执行
pub fn execute(
    stmt: Statement,
    db: &mut Database,
    accounts: Option<&mut Database>,
    session: &mut Session,
) -> Result<ResultSet, String> {
    let (stmt, view_target) = expand_views(stmt, db)?;
    authorize(&stmt, db, accounts.as_deref(), session, view_target.as_deref())?;
    match stmt {
        Statement::CreateTable { name, columns, checks } => {
            execute_create_table(name, columns, checks, db)
        }
        Statement::DropTable { name } => execute_drop_table(name, db),
        Statement::Insert { table, columns, rows } => execute_insert(table, columns, rows, db, session),
        Statement::Select { distinct, columns, table, joins, filter, group_by, having, order_by, limit, .. } => {
            execute_select(columns, distinct, table, joins, filter, group_by, having, order_by, limit, db)
        },
        Statement::Delete { table, filter } => execute_delete(table, filter, db, session),
        Statement::Begin => {
            if session.txn_id.is_some() {
                return Err("transaction already in progress".into());
            }
            let (txn_id, _begin_lsn) = db.txn_mgr().lock().unwrap().begin();
            session.txn_id = Some(txn_id);
            Ok(ResultSet::Ok)
        }
        Statement::Commit => {
            let txn_id = session.txn_id.ok_or("no transaction in progress")?;
            db.txn_mgr().lock().unwrap().commit(txn_id);
            session.txn_id = None;
            Ok(ResultSet::Ok)
        }
        Statement::Rollback => {
            let txn_id = session.txn_id.ok_or("no transaction in progress")?;
            let last_lsn = db.txn_mgr().lock().unwrap().last_lsn(txn_id);

            crate::recovery::restore::undo_txn(
                txn_id,
                last_lsn,
                db.buffer_pool(),
                db.log_manager(),
                db.log_path(),
            ).map_err(|e| format!("rollback failed: {}", e))?;

            db.txn_mgr().lock().unwrap().abort(txn_id);
            session.txn_id = None;
            Ok(ResultSet::Ok)
        }
        Statement::DropDatabase { name } => execute_drop_database(name, session),
        Statement::DropView { name } => execute_drop_view(name, db, session),
        Statement::Update { table, assignments, filter } => execute_update(table, assignments, filter, db, session),
        Statement::CreateUser { name, password } => {
            match accounts {
                Some(acc) => execute_create_user(name, password, acc, Some(db), session),
                None => execute_create_user(name, password, db, None, session),
            }
        }
        Statement::DropUser { name } => match accounts {
            Some(acc) => execute_drop_user(name, acc, Some(db), session),
            None => execute_drop_user(name, db, None, session),
        },
        Statement::Login { name, password } => {
            execute_login(name, password, accounts.as_deref().unwrap_or(db), session)
        }
        Statement::Grant { privs, table, user } => {
            execute_grant(privs, table, user, db, accounts.as_deref(), session)
        }
        Statement::Revoke { privs, table, user } => execute_revoke(privs, table, user, db, session),
        Statement::CreateDatabase { name } => execute_create_database(name, db),
        Statement::Use { name } => execute_use(name, db, session),
        Statement::CreateView { name, query } => execute_create_view(name, *query, db, session),
        Statement::ShowTables => execute_show_tables(db),
        Statement::ShowDatabases => {
            // 库清单不在 Database 里，标记后由服务器层用 DbRegistry 填
            session.pending_show_databases = true;
            Ok(ResultSet::Rows { columns: vec!["database".into()], rows: Vec::new() })
        }
        Statement::DescribeTable { name } => execute_describe(name, db),
        Statement::TruncateTable { name } => execute_truncate(name, db, session),
        Statement::AlterTable { table, action } => execute_alter_table(table, action, db),
    }
    }

/// 执行增删列操作
fn execute_alter_table(
    table: String,
    action: AlterAction,
    db: &mut Database,
) -> Result<ResultSet, String> {
    let Some(meta) = db.get_table_meta(&table) else {
        if load_view(db, &table)?.is_some() {
            return Err(format!("'{}' is a view, ALTER is not supported on views", table));
        }
        return Err(format!("table '{}' does not exist", table));
    };
    let mut cols: Vec<Column> = meta.columns.clone();

    let idx_of = |cols: &Vec<Column>, col: &str| -> Result<usize, String> {
        cols.iter()
            .position(|c| c.name == col)
            .ok_or_else(|| format!("column '{}' not found in table '{}'", col, table))
    };

    match action {
        AlterAction::RenameColumn { from, to } => {
            let idx = idx_of(&cols, &from)?;
            if cols.iter().any(|c| c.name == to) {
                return Err(format!("column '{}' already exists", to));
            }
            cols[idx].name = to;
        }
        AlterAction::SetDefault { column, value } => {
            let idx = idx_of(&cols, &column)?;
            cols[idx].default_value = match value {
                LitValue::Number(n) => Some(DefaultVal::Int(n as u32)),
                LitValue::Str(s) => Some(DefaultVal::Varchar(s)),
                LitValue::Null => None,
            };
        }
        AlterAction::DropDefault { column } => {
            let idx = idx_of(&cols, &column)?;
            cols[idx].default_value = None;
        }
    }

    db.alter_columns(&table, &cols)
        .map_err(|e| format!("alter_table failed: {}", e))?;
    Ok(ResultSet::Ok)
}

/// 执行清空表
fn execute_truncate(
    name: String,
    db: &mut Database,
    session: &mut Session,
) -> Result<ResultSet, String> {
    let mut table = match db.open_table(&name) {
        Ok(t) => t,
        Err(e) => {
            if load_view(db, &name)?.is_some() {
                return Err(format!("'{}' is a view, use DELETE FROM {}", name, name));
            }
            return Err(format!("open_table failed: {}", e));
        }
    };

    let rids: Vec<RowId> = table
        .scan_all()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(rid, _)| rid)
        .collect();

    let mut deleted = 0usize;
    for rid in rids {
        table
            .delete(rid, db.txn_mgr(), session.txn_id)
            .map_err(|e| format!("delete failed: {}", e))?;
        deleted += 1;
    }
    Ok(ResultSet::Affected(deleted))
}

/// 列出表的列结构
fn execute_describe(name: String, db: &Database) -> Result<ResultSet, String> {
    let columns = vec![
        "column".to_string(), "type".to_string(), "nullable".to_string(),
        "default".to_string(), "primary_key".to_string(), "unique".to_string(),
    ];

    if let Some(meta) = db.get_table_meta(&name) {
        let rows = meta
            .columns
            .iter()
            .map(|c| {
                let ty = match c.col_type {
                    ColumnType::Int => "INT".to_string(),
                    ColumnType::Varchar(n) => format!("VARCHAR({})", n),
                };
                let default = match &c.default_value {
                    Some(DefaultVal::Int(n)) => Some(n.to_string()),
                    Some(DefaultVal::Varchar(s)) => Some(s.clone()),
                    None => None,
                };
                vec![
                    Some(c.name.clone()),
                    Some(ty),
                    Some(if c.nullable { "1" } else { "0" }.to_string()),
                    default,
                    Some(if c.primary_key { "1" } else { "0" }.to_string()),
                    Some(if c.unique { "1" } else { "0" }.to_string()),
                ]
            })
            .collect();
        return Ok(ResultSet::Rows { columns, rows });
    }

    if let Some(v) = load_view(db, &name)? {
        let rows = v
            .columns
            .iter()
            .map(|c| {
                vec![
                    Some(c.clone()),
                    Some("VIEW".to_string()),
                    Some(String::new()),
                    Some(String::new()),
                    Some(String::new()),
                    Some(String::new()),
                ]
            })
            .collect();
        return Ok(ResultSet::Rows { columns, rows });
    }

    Err(format!("table '{}' does not exist", name))
}

/// 列出当前库所有表
fn execute_show_tables(db: &Database) -> Result<ResultSet, String> {
    let mut names: Vec<String> = db
        .list_tables()
        .into_iter()
        .filter(|n| !n.starts_with(INTERNAL_PREFIX))
        .map(|n| n.to_string())
        .collect();
    names.sort();
    let rows = names.into_iter().map(|n| vec![Some(n)]).collect();
    Ok(ResultSet::Rows { columns: vec!["table".into()], rows })
}

/// 执行建视图并校验定义
fn execute_create_view(
    name: String,
    query: Statement,
    db: &mut Database,
    session: &mut Session,
) -> Result<ResultSet, String> {
    if db.get_table_meta(&name).is_some() {
        return Err(format!("table '{}' already exists", name));
    }
    if name.starts_with(INTERNAL_PREFIX) {
        return Err(format!("'{}' is a reserved name", name));
    }
    ensure_views_table(db)?;
    if load_view(db, &name)?.is_some() {
        return Err(format!("view '{}' already exists", name));
    }

    let Statement::Select { distinct, columns, table, joins, filter, group_by, having, order_by, limit } = query
    else {
        return Err("view definition must be a SELECT".to_string());
    };
    if distinct {
        return Err("view definition does not support DISTINCT".into());
    }
    if !joins.is_empty() {
        return Err("view definition does not support JOIN".into());
    }
    if !group_by.is_empty() || having.is_some() {
        return Err("view definition does not support GROUP BY / HAVING".into());
    }
    if !order_by.is_empty() {
        return Err("view definition does not support ORDER BY".into());
    }
    if limit.is_some() {
        return Err("view definition does not support LIMIT".into());
    }

    if table.starts_with(INTERNAL_PREFIX) {
        return Err(format!("cannot create a view over internal table '{}'", table));
    }
    if load_view(db, &table)?.is_some() {
        return Err(format!("view '{}' cannot be based on another view", table));
    }
    let base = db.open_table(&table)
        .map_err(|_| format!("table '{}' does not exist", table))?;
    let base_cols: Vec<String> = base.columns.iter().map(|c| c.name.clone()).collect();

    let mut out_columns: Vec<SelectItem> = Vec::new();
    let mut out_names: Vec<String> = Vec::new();
    for item in columns {
        match item {
            SelectItem::Star => {
                for c in &base_cols {
                    out_columns.push(SelectItem::Column(c.clone()));
                    out_names.push(c.clone());
                }
            }
            SelectItem::Column(c) => {
                if !base_cols.iter().any(|x| x == &c) {
                    return Err(format!("column '{}' not found in table '{}'", c, table));
                }
                out_names.push(c.clone());
                out_columns.push(SelectItem::Column(c));
            }
            SelectItem::TableColumn { table: t, col } => {
                if t != table || !base_cols.iter().any(|x| x == &col) {
                    return Err(format!("column '{}.{}' not found in table '{}'", t, col, table));
                }
                out_names.push(col.clone());
                out_columns.push(SelectItem::Column(col));
            }
            SelectItem::Aggregate { .. } => {
                return Err("view definition does not support aggregate".into());
            }
        }
    }

    let definition = crate::sql::parser::select_to_sql(&Statement::Select {
        distinct: false,
        columns: out_columns,
        table: table.clone(),
        joins: vec![],
        filter,
        group_by: vec![],
        having: None,
        order_by: vec![],
        limit: None,
    })?;

    let mut views = db.open_table(VIEWS_TABLE).map_err(|e| e.to_string())?;
    let row = views
        .new_row()
        .put_varchar(&name).map_err(|e| e.to_string())?
        .put_varchar(&definition).map_err(|e| e.to_string())?
        .put_varchar(&table).map_err(|e| e.to_string())?
        .put_varchar(&out_names.join(",")).map_err(|e| e.to_string())?
        .build().map_err(|e| e.to_string())?;
    db.insert_in_txn(&mut views, row, session.txn_id)
        .map_err(|e| format!("create view failed: {}", e))?;

    Ok(ResultSet::Ok)
}
/// 执行删表
fn execute_drop_table(name: String, db: &mut Database) -> Result<ResultSet, String> {
    if db.get_table_meta(&name).is_none() && load_view(db, &name)?.is_some() {
        return Err(format!("'{}' is a view, use DROP VIEW", name));
    }
    db.drop_table(&name).map_err(|e| format!("drop_table failed: {}", e))?;
    Ok(ResultSet::Ok)
}

/// 执行删视图并清授权
fn execute_drop_view(name: String, db: &mut Database, session: &mut Session) -> Result<ResultSet, String> {
    if db.get_table_meta(VIEWS_TABLE).is_none() {
        return Err(format!("view '{}' does not exist", name));
    }
    let mut views = db.open_table(VIEWS_TABLE).map_err(|e| e.to_string())?;

    let mut doomed: Option<RowId> = None;
    for (rid, rec) in views.scan_all().map_err(|e| e.to_string())? {
        let vals = decode_row(&views, &rec)?;
        if let Some(Value::Str(n)) = vals.first() {
            if n.as_str() == name {
                doomed = Some(rid);
                break;
            }
        }
    }
    let rid = doomed.ok_or_else(|| format!("view '{}' does not exist", name))?;

    views.delete(rid, db.txn_mgr(), session.txn_id)
        .map_err(|e| format!("drop view failed: {}", e))?;
    drop(views);
    if db.get_table_meta(PRIVS_TABLE).is_some() {
        let mut privs_tbl = db.open_table(PRIVS_TABLE).map_err(|e| e.to_string())?;
        let mut stale: Vec<RowId> = Vec::new();
        for (prid, rec) in privs_tbl.scan_all().map_err(|e| e.to_string())? {
            let vals = decode_row(&privs_tbl, &rec)?;
            if let Some(Value::Str(t)) = vals.get(2) {
                if t.as_str() == name {
                    stale.push(prid);
                }
            }
        }
        for prid in stale {
            privs_tbl
                .delete(prid, db.txn_mgr(), session.txn_id)
                .map_err(|e| format!("drop view cleanup failed: {}", e))?;
        }
    }
    Ok(ResultSet::Ok)
}
/// 执行插入并校验约束
fn execute_insert(
    table_name: String,
    columns: Vec<String>,
    rows: Vec<Vec<Expr>>,
    db: &mut Database,
    session: &mut Session,
) -> Result<ResultSet, String> {
    let mut table = db.open_table(&table_name)
        .map_err(|e| format!("open_table failed: {}", e))?;

    let targets: Vec<usize> = if columns.is_empty() {
        (0..table.columns.len()).collect()
    } else {
        let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
        columns.iter().map(|name| {
            names.iter().position(|c| c == name)
                .ok_or_else(|| format!("column '{}' not found in INSERT", name))
        }).collect::<Result<Vec<usize>, String>>()?
    };

    let mut slot_of: Vec<Option<usize>> = vec![None; table.columns.len()];
    for (v_idx, &col_idx) in targets.iter().enumerate() {
        if slot_of[col_idx].is_some() {
            return Err(format!("duplicate column '{}' in INSERT", table.columns[col_idx].name));
        }
        slot_of[col_idx] = Some(v_idx);
    }

    let mut built: Vec<Row> = Vec::with_capacity(rows.len());
    for values in &rows {
        if values.len() != targets.len() {
            return Err(format!("expected {} values, got {}", targets.len(), values.len()));
        }
        let mut builder = table.new_row();
        for (i, col) in table.columns.iter().enumerate() {
            builder = match slot_of[i] {
                None => match &col.default_value {
                    Some(DefaultVal::Int(v)) => builder.put_int(*v),
                    Some(DefaultVal::Varchar(s)) => builder.put_varchar(s),
                    None => builder.put_null(),
                },
                Some(v_idx) => match &values[v_idx] {
                    Expr::Literal(LitValue::Number(n)) => builder.put_int(*n as u32),
                    Expr::Literal(LitValue::Str(s)) => builder.put_varchar(s),
                    Expr::Literal(LitValue::Null) => builder.put_null(),
                    other => {
                        return Err(format!("type mismatch on column '{}': got {:?}", col.name, other));
                    }
                },
            }
                .map_err(|e| e.to_string())?;
        }
        built.push(builder.build().map_err(|e| format!("row build failed: {}", e))?);
    }

    let count = built.len();
    let mut implicit_txn = None;
    let txn = match session.txn_id {
        Some(id) => Some(id),
        None if count > 1 => {
            let (id, _) = db.txn_mgr().lock().unwrap().begin();
            implicit_txn = Some(id);
            Some(id)
        }
        None => None,
    };

    let mut failure: Option<std::io::Error> = None;
    for row in built {
        if let Err(e) = db.insert_in_txn(&mut table, row, txn) {
            failure = Some(e);
            break;
        }
    }

    match (failure, implicit_txn) {
        (None, Some(id)) => {
            db.txn_mgr().lock().unwrap().commit(id);
            Ok(ResultSet::Affected(count))
        }
        (None, None) => Ok(ResultSet::Affected(count)),
        (Some(e), Some(id)) => {
            let last_lsn = db.txn_mgr().lock().unwrap().last_lsn(id);
            let _ = crate::recovery::restore::undo_txn(
                id,
                last_lsn,
                db.buffer_pool(),
                db.log_manager(),
                db.log_path(),
            );
            db.txn_mgr().lock().unwrap().abort(id);
            Err(format!("insert failed: {}", e))
        }
        (Some(e), None) => Err(format!("insert failed: {}", e)),
    }
}
/// 把列名解析成下标
fn resolve_column(name: &str, col_names: &[String]) -> Result<usize, String> {
    if let Some(i) = col_names.iter().position(|c| c == name) {
        return Ok(i);
    }

    if name.contains('.') {
        return Err(format!("column '{}' not found", name));
    }

    let hits: Vec<usize> = col_names
        .iter()
        .enumerate()
        .filter(|(_, c)| short_name(c) == name)
        .map(|(i, _)| i)
        .collect();

    match hits.len() {
        0 => Err(format!("column '{}' not found", name)),
        1 => Ok(hits[0]),
        _ => Err(format!("ambiguous column '{}'", name)),
    }
}
/// 去掉表名限定取列名
fn short_name(full: &str) -> &str {
    full.rsplit_once('.').map(|(_, c)| c).unwrap_or(full)
}
/// 取排序项对应的列名
fn order_key_name(e: &Expr) -> Result<String, String> {
    match e {
        Expr::Column(name) => Ok(name.clone()),
        Expr::QualifiedColumn { table, col } => Ok(format!("{}.{}", table, col)),
        Expr::Aggregate { func, column } => Ok(agg_name(func, column)),
        other => Err(format!(
            "ORDER BY only supports a column or an aggregate function, got {:?}", other)),
    }
}
/// 求一个标量表达式的值
fn eval_scalar(e: &Expr, col_names: &[String], vals: &[Value]) -> Result<Value, String> {
    match e {
        Expr::Column(name) => {
            let idx = resolve_column(name, col_names)?;
            let v = vals.get(idx)
                .ok_or_else(|| format!("column '{}' is not available yet", name))?;
            Ok(v.clone())
        }
        Expr::QualifiedColumn { table, col } => {
            let full = format!("{}.{}", table, col);
            let idx = resolve_column(&full, col_names)?;
            let v = vals.get(idx)
                .ok_or_else(|| format!("column '{}' is not available yet", full))?;
            Ok(v.clone())
        }
        Expr::Literal(LitValue::Number(n)) => Ok(Value::Int(*n)),
        Expr::Literal(LitValue::Str(s)) => Ok(Value::Str(s.clone())),
        Expr::Literal(LitValue::Null) => Ok(Value::Null),
        Expr::Aggregate { func, column } => {
            let name = agg_name(func, column);
            let idx = resolve_column(&name, col_names).map_err(|_| {
                format!(
                    "aggregate '{}' is only available in HAVING and must also appear in the SELECT list",
                    name)
            })?;
            let v = vals.get(idx)
                .ok_or_else(|| format!("aggregate '{}' is not available yet", name))?;
            Ok(v.clone())
        }
        other => Err(format!("unsupported scalar: {:?}", other)),
    }
}
/// 按比较运算符算三值结果
fn compare(l: &Value, op: &BinOp, r: &Value) -> Result<Tri, String> {
    if matches!(l, Value::Null) || matches!(r, Value::Null) {
        return Ok(Tri::Unknown);
    }
    let ord = match (l, r) {
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Str(a), Value::Str(b)) => a.cmp(b),
        _ => return Err(format!("cannot compare {:?} with {:?}", l, r)),
    };
    Ok(Tri::from(match op {
        BinOp::Eq => ord == Ordering::Equal,
        BinOp::Neq => ord != Ordering::Equal,
        BinOp::Lt => ord == Ordering::Less,
        BinOp::Le => ord != Ordering::Greater,
        BinOp::Gt => ord == Ordering::Greater,
        BinOp::Ge => ord != Ordering::Less,
    }))
}

/// 判断文本是否匹配通配模式
fn like_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut last_star_p, mut last_star_t) = (usize::MAX, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == t[ti] || p[pi] == '_') {
            ti += 1; pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            last_star_p = pi; last_star_t = ti;
            pi += 1;
        } else if last_star_p != usize::MAX {
            pi = last_star_p + 1;
            last_star_t += 1;
            ti = last_star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' { pi += 1; }
    pi == p.len()
}

/// 求布尔表达式的三值结果
pub(crate) fn eval_expr(expr: &Expr, col_names: &[String], vals: &[Value]) -> Result<Tri, String> {
    match expr {
        Expr::BinOp { left, op, right } => {
            let l = eval_scalar(left, col_names, vals)?;
            let r = eval_scalar(right, col_names, vals)?;
            compare(&l, op, &r)
        }
        Expr::And(a, b) => Ok(eval_expr(a, col_names, vals)?.and(eval_expr(b, col_names, vals)?)),
        Expr::Or(a, b) => Ok(eval_expr(a, col_names, vals)?.or(eval_expr(b, col_names, vals)?)),
        Expr::Not(a) => Ok(eval_expr(a, col_names, vals)?.not()),
        Expr::Like { expr, pattern } => {
            let v = eval_scalar(expr, col_names, vals)?;
            if matches!(v, Value::Null) {
                return Ok(Tri::Unknown);
            }
            Ok(Tri::from(like_match(&v.to_string_readable(), pattern)))
        }
        Expr::IsNull { expr, negated } => {
            let v = eval_scalar(expr, col_names, vals)?;
            let is_null = matches!(v, Value::Null);
            Ok(Tri::from(is_null != *negated))
        }
        other => Err(format!("unsupported filter expression: {:?}", other)),
    }
}

impl From<bool> for Tri {
    /// 由布尔值转成三值
    fn from(b: bool) -> Self {
        if b { Tri::True } else { Tri::False }
    }
}
/// 排序时比较两个值
fn cmp_for_sort(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        (Value::Int(_), Value::Str(_)) => Ordering::Less,
        (Value::Str(_), Value::Int(_)) => Ordering::Greater,
    }
}
/// 判断一行是否满足连接条件
fn eval_join_cond(join: &JoinClause, col_names: &[String], vals: &[Value]) -> Result<bool, String> {
    let li = resolve_column(&join.left_col, col_names)?;
    let ri = resolve_column(&join.right_col, col_names)?;

    let l = vals.get(li)
        .ok_or_else(|| format!("JOIN ON references a table not joined yet: {}", join.left_col))?;
    let r = vals.get(ri)
        .ok_or_else(|| format!("JOIN ON references a table not joined yet: {}", join.right_col))?;

    if matches!(l, Value::Null) || matches!(r, Value::Null) {
        return Ok(false);
    }
    Ok(l == r)
}

/// 深度优先枚举连接组合
fn join_dfs(
    rows_by_table: &[Vec<Vec<Value>>],
    joins: &[JoinClause],
    depth: usize,
    current: &mut Vec<Value>,
    col_names: &[String],
    out: &mut Vec<Vec<Value>>,
) -> Result<(), String> {
    if depth == rows_by_table.len() {
        out.push(current.clone());
        return Ok(());
    }

    for row in &rows_by_table[depth] {
        let saved = current.len();
        current.extend_from_slice(row);

        let matched = if depth == 0 {
            true
        } else {
            eval_join_cond(&joins[depth - 1], col_names, current)?
        };

        if matched {
            join_dfs(rows_by_table, joins, depth + 1, current, col_names, out)?;
        }
        current.truncate(saved);
    }
    Ok(())
}

#[derive(Default)]
struct AggState {
    non_null: usize,
    sum: i64,
    has_str: bool,
    min: Option<Value>,
    max: Option<Value>,
}

impl AggState {
    /// 用一行值更新聚合状态
    fn update(&mut self, v: &Value) {
        if matches!(v, Value::Null) {
            return;
        }
        self.non_null += 1;
        match v {
            Value::Int(n) => self.sum += *n,
            Value::Str(_) => self.has_str = true,
            Value::Null => {}
        }
        if self.min.as_ref().map_or(true, |m| cmp_for_sort(v, m) == Ordering::Less) {
            self.min = Some(v.clone());
        }
        if self.max.as_ref().map_or(true, |m| cmp_for_sort(v, m) == Ordering::Greater) {
            self.max = Some(v.clone());
        }
    }

    /// 产出聚合的最终结果
    fn finish(&self, func: &AggFunc) -> Result<Value, String> {
        match func {
            AggFunc::Count => Ok(Value::Int(self.non_null as i64)),
            AggFunc::Min => Ok(self.min.clone().unwrap_or(Value::Null)),
            AggFunc::Max => Ok(self.max.clone().unwrap_or(Value::Null)),
            AggFunc::Sum | AggFunc::Avg => {
                if self.non_null == 0 {
                    return Ok(Value::Null);
                }
                if self.has_str {
                    return Err(format!("{:?} requires an INT column", func));
                }
                if matches!(func, AggFunc::Avg) {
                    Ok(Value::Int(self.sum / self.non_null as i64))
                } else {
                    Ok(Value::Int(self.sum))
                }
            }
        }
    }
}

/// 拼出聚合列的输出名
fn agg_name(func: &AggFunc, column: &str) -> String {
    let f = match func {
        AggFunc::Sum => "SUM",
        AggFunc::Count => "COUNT",
        AggFunc::Avg => "AVG",
        AggFunc::Min => "MIN",
        AggFunc::Max => "MAX",
    };
    format!("{}({})", f, column)
}

/// 分组并计算聚合
fn aggregate_rows(
    columns: &[SelectItem],
    group_by: &[String],
    col_names: &[String],
    multi: bool,
    decoded: Vec<Vec<Value>>,
) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    let group_idx: Vec<usize> = group_by
        .iter()
        .map(|c| resolve_column(c, col_names))
        .collect::<Result<Vec<_>, _>>()?;

    for item in columns {
        match item {
            SelectItem::Star => {
                return Err("SELECT * cannot be combined with GROUP BY or aggregate functions".into());
            }
            SelectItem::Column(name) => {
                let i = resolve_column(name, col_names)?;
                if !group_idx.contains(&i) {
                    return Err(format!(
                        "column '{}' must appear in GROUP BY or be used in an aggregate", name));
                }
            }
            SelectItem::TableColumn { table, col } => {
                let full = format!("{}.{}", table, col);
                let i = resolve_column(&full, col_names)?;
                if !group_idx.contains(&i) {
                    return Err(format!(
                        "column '{}' must appear in GROUP BY or be used in an aggregate", full));
                }
            }
            SelectItem::Aggregate { column, .. } => {
                if column != "*" {
                    resolve_column(column, col_names)?;
                }
            }
        }
    }

    let mut groups: Vec<Vec<Vec<Value>>> = Vec::new();
    let mut index: HashMap<Vec<Option<String>>, usize> = HashMap::new();
    for row in decoded {
        let key: Vec<Option<String>> = group_idx.iter().map(|&i| row[i].to_cell()).collect();
        match index.get(&key) {
            Some(&g) => groups[g].push(row),
            None => {
                index.insert(key, groups.len());
                groups.push(vec![row]);
            }
        }
    }

    if group_idx.is_empty() && groups.is_empty() {
        groups.push(Vec::new());
    }

    let mut out_names: Vec<String> = Vec::with_capacity(columns.len());
    for item in columns {
        out_names.push(match item {
            SelectItem::Star => unreachable!("已在 ② 拦掉"),
            SelectItem::Column(name) => {
                let i = resolve_column(name, col_names)?;
                if multi { col_names[i].clone() } else { short_name(&col_names[i]).to_string() }
            }
            SelectItem::TableColumn { table, col } => {
                let full = format!("{}.{}", table, col);
                let i = resolve_column(&full, col_names)?;
                if multi { col_names[i].clone() } else { col.to_string() }
            }
            SelectItem::Aggregate { func, column } => agg_name(func, column),
        });
    }

    let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for rows in &groups {
        let mut vals: Vec<Value> = Vec::with_capacity(columns.len());
        for item in columns {
            match item {
                SelectItem::Star => unreachable!("已在 ② 拦掉"),
                SelectItem::Column(name) => {
                    let i = resolve_column(name, col_names)?;
                    let first = rows.first().ok_or("internal: plain column in an empty group")?;
                    vals.push(first[i].clone());
                }
                SelectItem::TableColumn { table, col } => {
                    let full = format!("{}.{}", table, col);
                    let i = resolve_column(&full, col_names)?;
                    let first = rows.first().ok_or("internal: plain column in an empty group")?;
                    vals.push(first[i].clone());
                }
                SelectItem::Aggregate { func, column } => {
                    if column == "*" {
                        vals.push(Value::Int(rows.len() as i64));
                    } else {
                        let i = resolve_column(column, col_names)?;
                        let mut st = AggState::default();
                        for r in rows {
                            st.update(&r[i]);
                        }
                        vals.push(st.finish(func)?);
                    }
                }
            }
        }
        out_rows.push(vals);
    }

    Ok((out_names, out_rows))
}

/// 按指定列去重
fn take_distinct(rows: Vec<Vec<Value>>, key_idx: &[usize]) -> Vec<Vec<Value>> {
    let mut seen: HashSet<Vec<Option<String>>> = HashSet::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let key: Vec<Option<String>> = key_idx.iter().map(|&i| row[i].to_cell()).collect();
        if seen.insert(key) {
            out.push(row);
        }
    }
    out
}
/// 执行查询并组装结果
fn execute_select(
    columns: Vec<SelectItem>,
    distinct: bool,
    table_name: String,
    joins: Vec<JoinClause>,
    filter: Option<Expr>,
    group_by: Vec<String>,
    having: Option<Expr>,
    order_by: Vec<OrderByItem>,
    limit: Option<usize>,
    db: &mut Database,
) -> Result<ResultSet, String> {
    let multi = !joins.is_empty();

    let mut tables: Vec<(String, Table)> = Vec::with_capacity(joins.len() + 1);
    tables.push((
        table_name.clone(),
        db.open_table(&table_name)
            .map_err(|e| format!("open_table failed: {}", e))?,
    ));
    for j in &joins {
        let t = db.open_table(&j.table)
            .map_err(|e| format!("open_table '{}' failed: {}", j.table, e))?;
        tables.push((j.table.clone(), t));
    }
    let mut col_names: Vec<String> = Vec::new();
    for (tname, t) in &tables {
        for c in &t.columns {
            col_names.push(format!("{}.{}", tname, c.name));
        }
    }
    let width = col_names.len();

    let mut rows_by_table: Vec<Vec<Vec<Value>>> = Vec::with_capacity(tables.len());
    for (_, t) in &tables {
        let scanned = t.scan_all().map_err(|e| format!("scan_all failed: {}", e))?;
        let mut rows = Vec::with_capacity(scanned.len());
        for (_, rec) in &scanned {
            rows.push(decode_row(t, rec)?);
        }
        rows_by_table.push(rows);
    }

    let mut decoded: Vec<Vec<Value>> = Vec::new();
    if multi {
        let mut cur: Vec<Value> = Vec::with_capacity(width);
        join_dfs(&rows_by_table, &joins, 0, &mut cur, &col_names, &mut decoded)?;
    } else {
        decoded = rows_by_table.pop().unwrap_or_default();
    }

    if let Some(f) = &filter {
        let mut kept = Vec::with_capacity(decoded.len());
        for vals in decoded {
            if eval_expr(f, &col_names, &vals)? == Tri::True {
                kept.push(vals);
            }
        }
        decoded = kept;
    }

    let has_agg = columns.iter().any(|c| matches!(c, SelectItem::Aggregate { .. }));

    if having.is_some() && !has_agg && group_by.is_empty() {
        return Err("HAVING requires GROUP BY or an aggregate function in the SELECT list".into());
    }

    if has_agg || !group_by.is_empty() {
        let (out_names, mut out_rows) =
            aggregate_rows(&columns, &group_by, &col_names, multi, decoded)?;

        if let Some(h) = &having {
            let mut kept: Vec<Vec<Value>> = Vec::with_capacity(out_rows.len());
            for vals in out_rows {
                if eval_expr(h, &out_names, &vals)? == Tri::True {
                    kept.push(vals);
                }
            }
            out_rows = kept;
        }

        let mut sort_keys: Vec<(usize, bool)> = Vec::new();
        for item in &order_by {
            let name = order_key_name(&item.expr)?;
            let idx = resolve_column(&name, &out_names).map_err(|_| {
                format!("ORDER BY '{}' must be a column in the select list when aggregating", name)
            })?;
            sort_keys.push((idx, item.asc));
        }
        if !sort_keys.is_empty() {
            out_rows.sort_by(|a, b| {
                for &(idx, asc) in &sort_keys {
                    let ord = cmp_for_sort(&a[idx], &b[idx]);
                    if ord != Ordering::Equal {
                        return if asc { ord } else { ord.reverse() };
                    }
                }
                Ordering::Equal
            });
        }
        if distinct {
            let all_cols: Vec<usize> = (0..out_names.len()).collect();
            out_rows = take_distinct(out_rows, &all_cols);
        }

        if let Some(limit) = limit {
            out_rows = out_rows.into_iter().take(limit).collect();
        }

        let rows: Vec<Vec<Option<String>>> = out_rows
            .iter()
            .map(|vals| vals.iter().map(|v| v.to_cell()).collect())
            .collect();
        return Ok(ResultSet::Rows { columns: out_names, rows });
    }

    let proj: Vec<usize> = match &columns[..] {
        [SelectItem::Star] => (0..width).collect(),
        items => {
            let mut idxs = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    SelectItem::Column(name) => idxs.push(resolve_column(name, &col_names)?),
                    SelectItem::TableColumn { table, col } => {
                        let full = format!("{}.{}", table, col);
                        idxs.push(resolve_column(&full, &col_names)?);
                    }
                    other => return Err(format!("unsupported select item: {:?}", other)),
                }
            }
            idxs
        }
    };
    if distinct {
        for item in &order_by {
            let name = order_key_name(&item.expr)?;
            let in_output = resolve_column(&name, &col_names)
                .ok()
                .map_or(false, |i| proj.contains(&i));
            if !in_output {
                return Err(format!(
                    "ORDER BY '{}' must be a column in the select list when using DISTINCT", name));
            }
        }
    }

    let mut sort_keys: Vec<(usize, bool)> = Vec::new();
    for item in &order_by {
        if matches!(&item.expr, Expr::Aggregate { .. }) {
            return Err(
                "ORDER BY cannot use an aggregate function unless the query aggregates".into());
        }
        let name = order_key_name(&item.expr)?;
        sort_keys.push((resolve_column(&name, &col_names)?, item.asc));
    }
    if !sort_keys.is_empty() {
        decoded.sort_by(|a, b| {
            for &(idx, asc) in &sort_keys {
                let ord = cmp_for_sort(&a[idx], &b[idx]);
                if ord != Ordering::Equal {
                    return if asc { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        });
    }
    if distinct {
        decoded = take_distinct(decoded, &proj);
    }

    if let Some(limit) = limit {
        decoded = decoded.into_iter().take(limit).collect();
    }

    let rows: Vec<Vec<Option<String>>> = decoded
        .iter()
        .map(|vals| proj.iter().map(|&i| vals[i].to_cell()).collect())
        .collect();
    let out_col_names: Vec<String> = proj
        .iter()
        .map(|&i| {
            if multi {
                col_names[i].clone()
            } else {
                short_name(&col_names[i]).to_string()
            }
        })
        .collect();
    Ok(ResultSet::Rows { columns: out_col_names, rows })
}
/// 执行删除
fn execute_delete(t: String, f: Option<Expr>, db: &mut Database, session: &mut Session) -> Result<ResultSet, String> {
    let mut table = db.open_table(&t)
        .map_err(|e| format!("open_table failed: {}", e))?;

    let all_col_names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    let out_rows = table.scan_all().map_err(|e| format!("scan_all failed: {}", e))?;

    let mut row_ids = Vec::new();
    for (row_id, record) in &out_rows {
        let vals = decode_row(&table, record)?;
        if let Some(f) = &f {
            if eval_expr(f, &all_col_names, &vals)? != Tri::True {
                continue;
            }
        }
        row_ids.push(*row_id);
    }

    let count = row_ids.len();
    for row_id in row_ids {
        table.delete(row_id, db.txn_mgr(), session.txn_id)
            .map_err(|e| format!("delete failed: {}", e))?;
    }
    Ok(ResultSet::Affected(count))
}

/// 校验更新后唯一键不冲突
fn check_update_unique_keys(table: &Table, plan: &[(RowId, Vec<Value>)]) -> Result<(), String> {
    let unique_cols: Vec<usize> = table.columns.iter().enumerate()
        .filter(|(_, c)| c.primary_key || c.unique)
        .map(|(i, _)| i)
        .collect();
    if unique_cols.is_empty() {
        return Ok(());
    }

    let changing: HashSet<RowId> = plan.iter().map(|(id, _)| *id).collect();
    let mut occupied: Vec<HashSet<String>> = unique_cols.iter().map(|_| HashSet::new()).collect();

    for (row_id, record) in table.scan_all().map_err(|e| format!("scan_all failed: {}", e))? {
        if changing.contains(&row_id) {
            continue;
        }
        let vals = decode_row(table, &record)?;
        for (pos, &ci) in unique_cols.iter().enumerate() {
            if let Some(s) = vals[ci].to_cell() {
                occupied[pos].insert(s);
            }
        }
    }

    for (_, new_vals) in plan {
        for (pos, &ci) in unique_cols.iter().enumerate() {
            if let Some(s) = new_vals[ci].to_cell() {
                if !occupied[pos].insert(s) {
                    let col = &table.columns[ci];
                    let kind = if col.primary_key { "PRIMARY KEY" } else { "UNIQUE" };
                    return Err(format!("Duplicate value for {} column '{}'", kind, col.name));
                }
            }
        }
    }
    Ok(())
}

/// 执行更新
fn execute_update(
    table_name: String,
    assignments: Vec<(String, Expr)>,
    filter: Option<Expr>,
    db: &mut Database,
    session: &mut Session,
) -> Result<ResultSet, String> {
    if assignments.is_empty() {
        return Err("UPDATE requires at least one assignment".to_string());
    }

    let mut table = db.open_table(&table_name)
        .map_err(|e| format!("open_table failed: {}", e))?;
    let all_col_names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();

    let mut set_items: Vec<(usize, Expr)> = Vec::new();
    for (name, expr) in assignments {
        let idx = all_col_names.iter().position(|c| c == &name)
            .ok_or_else(|| format!("column '{}' not found in UPDATE", name))?;
        set_items.push((idx, expr));
    }

    let scanned = table.scan_all().map_err(|e| format!("scan_all failed: {}", e))?;
    let mut plan: Vec<(RowId, Vec<Value>)> = Vec::new();
    for (row_id, record) in &scanned {
        let old_vals = decode_row(&table, record)?;
        if let Some(f) = &filter {
            if eval_expr(f, &all_col_names, &old_vals)? != Tri::True {
                continue;
            }
        }
        let mut new_vals = old_vals.clone();
        for (idx, expr) in &set_items {
            new_vals[*idx] = eval_scalar(expr, &all_col_names, &old_vals)?;
        }
        plan.push((*row_id, new_vals));
    }
    if plan.is_empty() {
        return Ok(ResultSet::Affected(0));
    }

    let mut rows: Vec<(RowId, Row)> = Vec::with_capacity(plan.len());
    for (row_id, new_vals) in &plan {
        let mut builder = table.new_row();
        for (i, v) in new_vals.iter().enumerate() {
            builder = match v {
                Value::Int(n) => builder.put_int(*n as u32),
                Value::Str(s) => builder.put_varchar(s),
                Value::Null => builder.put_null(),
            }
            .map_err(|e| format!("column '{}': {}", all_col_names[i], e))?;
        }
        let row = builder.build().map_err(|e| format!("build row failed: {}", e))?;
        rows.push((*row_id, row));
    }
    check_update_unique_keys(&table, &plan)?;
    for (_, new_vals) in &plan {
        table.check_constraints(new_vals).map_err(|e| e.to_string())?;
    }

    let count = rows.len();
    for (row_id, row) in rows {
        let in_place = table
            .try_update_in_place(row_id, &row, db.txn_mgr(), session.txn_id)
            .map_err(|e| format!("update row failed: {}", e))?;
        if in_place {
            continue;
        }
        table.delete(row_id, db.txn_mgr(), session.txn_id)
            .map_err(|e| format!("delete old row failed: {}", e))?;
        db.insert_in_txn(&mut table, row, session.txn_id)
            .map_err(|e| format!("insert new row failed: {}", e))?;
    }

    Ok(ResultSet::Affected(count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::Lexer;
    use crate::sql::parser::Parser;

    /// 执行一条 SQL 文本
    fn exec_sql(db: &mut Database, session: &mut Session, sql: &str) -> Result<ResultSet, String> {
        let tokens = Lexer::new(sql).tokenize()?;
        let stmt = Parser::new(tokens).parse()?;
        execute(stmt, db, None, session)
    }

    /// 取全局库锁以串行化测试
    fn db_lock() -> std::sync::MutexGuard<'static, ()> {
        use std::sync::{Mutex, OnceLock};
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    const TEST_DB: &str = "./data/test_executor.db";
    const TEST_LOG: &str = "./data/test_executor.log";

    fn open_test_db() -> Database {
        let _ = std::fs::remove_file(TEST_DB);
        let _ = std::fs::remove_file(TEST_LOG);
        Database::open_at(TEST_DB, TEST_LOG).expect("open test db")
    }

    fn cell(c: &Option<String>) -> String {
        c.clone().unwrap_or_else(|| "NULL".to_string())
    }

    fn cells(row: &[Option<String>]) -> Vec<String> {
        row.iter().map(cell).collect()
    }

    fn cells_all(rows: &[Vec<Option<String>>]) -> Vec<Vec<String>> {
        rows.iter().map(|r| cells(r)).collect()
    }

    #[test]
    fn test_e2e_show_tables() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE st_a (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "CREATE TABLE st_b (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW st_v AS SELECT id FROM st_a").unwrap();
        exec_sql(&mut db, &mut session, "CREATE USER st_admin PASSWORD 'pw'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN st_admin PASSWORD 'pw'").unwrap();

        let r = exec_sql(&mut db, &mut session, "SHOW TABLES").unwrap();
        let ResultSet::Rows { columns, rows } = r else {
            panic!("SHOW TABLES 必须返回结果集");
        };
        assert_eq!(columns, vec!["table".to_string()]);
        assert_eq!(
            cells_all(&rows),
            vec![vec!["st_a".to_string()], vec!["st_b".to_string()]]
        );
        for row in &rows {
            let name = cell(&row[0]);
            assert!(!name.starts_with("__minidb_"), "内部表泄漏：{}", name);
            assert_ne!(name, "st_v", "视图不是表，不该出现在 SHOW TABLES");
        }
    }

    #[test]
    fn test_e2e_describe() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(
            &mut db,
            &mut session,
            "CREATE TABLE d_t (id INT PRIMARY KEY, name VARCHAR(32) NOT NULL UNIQUE, age INT DEFAULT 18)",
        )
        .unwrap();

        let r = exec_sql(&mut db, &mut session, "DESCRIBE d_t").unwrap();
        let ResultSet::Rows { columns, rows } = r else {
            panic!("DESCRIBE 必须返回结果集");
        };
        assert_eq!(
            columns,
            vec!["column", "type", "nullable", "default", "primary_key", "unique"]
                .into_iter().map(|s| s.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(rows.len(), 3);

        assert_eq!(cells(&rows[0]), vec!["id", "INT", "0", "NULL", "1", "1"]);
        assert_eq!(cells(&rows[1]), vec!["name", "VARCHAR(32)", "0", "NULL", "0", "1"]);
        assert_eq!(cells(&rows[2]), vec!["age", "INT", "1", "18", "0", "0"]);

        assert_err_contains(
            exec_sql(&mut db, &mut session, "DESCRIBE nosuch"),
            "does not exist",
        );
    }

    #[test]
    fn test_e2e_truncate() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE tr_t (id INT PRIMARY KEY)").unwrap();
        for i in 1..=3 {
            exec_sql(&mut db, &mut session, &format!("INSERT INTO tr_t VALUES ({})", i)).unwrap();
        }

        match exec_sql(&mut db, &mut session, "TRUNCATE TABLE tr_t").unwrap() {
            ResultSet::Affected(n) => assert_eq!(n, 3),
            other => panic!("TRUNCATE 应返回受影响行数，实际 {:?}", other),
        }
        let r = exec_sql(&mut db, &mut session, "SELECT * FROM tr_t").unwrap();
        let ResultSet::Rows { rows, .. } = r else { panic!("SELECT 应返回结果集") };
        assert_eq!(rows.len(), 0, "清表后不应有残留行");

        for i in 1..=3 {
            exec_sql(&mut db, &mut session, &format!("INSERT INTO tr_t VALUES ({})", i)).unwrap();
        }
        exec_sql(&mut db, &mut session, "BEGIN").unwrap();
        match exec_sql(&mut db, &mut session, "TRUNCATE TABLE tr_t").unwrap() {
            ResultSet::Affected(n) => assert_eq!(n, 3),
            other => panic!("事务内 TRUNCATE 也应返回行数，实际 {:?}", other),
        }
        exec_sql(&mut db, &mut session, "ROLLBACK").unwrap();

        let r = exec_sql(&mut db, &mut session, "SELECT * FROM tr_t").unwrap();
        let ResultSet::Rows { rows, .. } = r else { panic!("SELECT 应返回结果集") };
        assert_eq!(rows.len(), 3, "ROLLBACK 后 3 行必须全部回来");
    }

    #[test]
    fn test_e2e_alter_table() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(
            &mut db,
            &mut session,
            "CREATE TABLE a_t (id INT PRIMARY KEY, name VARCHAR(20), age INT)",
        )
        .unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO a_t VALUES (1, 'Alice', 20)").unwrap();

        exec_sql(&mut db, &mut session, "ALTER TABLE a_t RENAME COLUMN name TO full_name").unwrap();
        let r = exec_sql(&mut db, &mut session, "SELECT full_name FROM a_t").unwrap();
        let ResultSet::Rows { rows, .. } = r else { panic!("SELECT 应返回结果集") };
        assert_eq!(cells_all(&rows), vec![vec!["Alice".to_string()]]);
        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT name FROM a_t"), "not found");

        exec_sql(&mut db, &mut session, "ALTER TABLE a_t SET DEFAULT age = 30").unwrap();
        let r = exec_sql(&mut db, &mut session, "DESCRIBE a_t").unwrap();
        let ResultSet::Rows { rows, .. } = r else { panic!("DESCRIBE 应返回结果集") };
        assert_eq!(cell(&rows[2][3]), "30");

        exec_sql(&mut db, &mut session, "ALTER TABLE a_t DROP DEFAULT age").unwrap();
        let r = exec_sql(&mut db, &mut session, "DESCRIBE a_t").unwrap();
        let ResultSet::Rows { rows, .. } = r else { panic!("DESCRIBE 应返回结果集") };
        assert_eq!(rows[2][3], None, "删默认值后必须是 NULL，不能是空串");

        assert_err_contains(
            exec_sql(&mut db, &mut session, "ALTER TABLE a_t ADD COLUMN x INT"),
            "not supported yet",
        );
        assert_err_contains(
            exec_sql(&mut db, &mut session, "ALTER TABLE a_t RENAME TO b_t"),
            "not supported yet",
        );
        assert_err_contains(
            exec_sql(&mut db, &mut session, "ALTER TABLE a_t DROP COLUMN age"),
            "not supported yet",
        );

        assert_err_contains(
            exec_sql(&mut db, &mut session, "ALTER TABLE nosuch RENAME COLUMN a TO b"),
            "does not exist",
        );
    }

    #[test]
    fn test_e2e_create_and_insert() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        let r = exec_sql(&mut db, &mut session,
                         "CREATE TABLE e2e_users (id INT PRIMARY KEY, name VARCHAR(50))").unwrap();
        assert!(matches!(r, ResultSet::Ok));

        let r = exec_sql(&mut db, &mut session,
                         "INSERT INTO e2e_users VALUES (1, 'Alice')").unwrap();
        assert!(matches!(r, ResultSet::Affected(1)));

        let err = exec_sql(&mut db, &mut session,
                           "INSERT INTO e2e_users VALUES ('oops', 'Bob')").unwrap_err();
        assert!(err.contains("type mismatch"), "expected type mismatch, got: {}", err);

        let err = exec_sql(&mut db, &mut session,
                           "INSERT INTO e2e_users VALUES (99)").unwrap_err();
        assert!(err.contains("expected 2 values"), "got: {}", err);

        let _ = exec_sql(&mut db, &mut session, "DROP TABLE e2e_users");
        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_select_star() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE q_users (id INT PRIMARY KEY, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO q_users VALUES (1, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO q_users VALUES (2, 'Bob')").unwrap();

        let r = exec_sql(&mut db, &mut session, "SELECT * FROM q_users").unwrap();
        match r {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["id".to_string(), "name".to_string()]);
                assert_eq!(rows.len(), 2);
                assert_eq!(cells(&rows[0]), vec!["1".to_string(), "Alice".to_string()]);
                assert_eq!(cells(&rows[1]), vec!["2".to_string(), "Bob".to_string()]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_select_where_gt() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE w_emp (id INT PRIMARY KEY, age INT, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO w_emp VALUES (1, 20, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO w_emp VALUES (2, 17, 'Bob')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO w_emp VALUES (3, 25, 'Carter')").unwrap();

        let r = exec_sql(&mut db, &mut session, "SELECT * FROM w_emp WHERE age > 18").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 2);
                assert_eq!(cell(&rows[0][2]), "Alice".to_string());
                assert_eq!(cell(&rows[1][2]), "Carter".to_string());
            }
            other => panic!("expected Rows, got {:?}", other),
        }
        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_select_where_and_like() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE w_emp2 (id INT PRIMARY KEY, age INT, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO w_emp2 VALUES (1, 20, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO w_emp2 VALUES (2, 20, 'Alan')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO w_emp2 VALUES (3, 30, 'Alan')").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "SELECT * FROM w_emp2 WHERE age = 20 AND name LIKE 'Al%'").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 2);
                assert_eq!(cell(&rows[0][2]), "Alice".to_string());
                assert_eq!(cell(&rows[1][2]), "Alan".to_string());
            }
            other => panic!("expected Rows, got {:?}", other),
        }
        let _ = db.shutdown();
    }

    #[test]
    fn test_select_unknown_column_errors() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE w_bad (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO w_bad VALUES (1)").unwrap();

        let err = exec_sql(&mut db, &mut session, "SELECT * FROM w_bad WHERE foo = 1").unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_select_projection() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE p_emp (id INT PRIMARY KEY, age INT, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO p_emp VALUES (1, 20, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO p_emp VALUES (2, 17, 'Bob')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO p_emp VALUES (3, 25, 'Carter')").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "SELECT name FROM p_emp WHERE age > 18").unwrap();
        match r {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["name".to_string()]);
                assert_eq!(cells_all(&rows), vec![
                    vec!["Alice".to_string()],
                    vec!["Carter".to_string()],
                ]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session, "SELECT ghost FROM p_emp").unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_delete() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE d_emp (id INT PRIMARY KEY, age INT, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO d_emp VALUES (1, 20, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO d_emp VALUES (2, 17, 'Bob')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO d_emp VALUES (3, 25, 'Carter')").unwrap();

        let r = exec_sql(&mut db, &mut session, "DELETE FROM d_emp WHERE age < 18").unwrap();
        assert!(matches!(r, ResultSet::Affected(1)), "got {:?}", r);

        let r = exec_sql(&mut db, &mut session, "SELECT name FROM d_emp").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 2);
                assert!(!rows.iter().any(|row| cell(&row[0]) == "Bob"));
            }
            other => panic!("expected Rows, got {:?}", other),
        }
        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_begin_commit() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE t_emp (id INT PRIMARY KEY, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "BEGIN").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO t_emp VALUES (1, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO t_emp VALUES (2, 'Bob')").unwrap();
        assert!(session.txn_id.is_some());
        exec_sql(&mut db, &mut session, "COMMIT").unwrap();
        assert!(session.txn_id.is_none());

        match exec_sql(&mut db, &mut session, "SELECT * FROM t_emp").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 2),
            other => panic!("got {:?}", other),
        }
        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_rollback_undoes_insert() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE r_emp (id INT PRIMARY KEY, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "BEGIN").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO r_emp VALUES (1, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO r_emp VALUES (2, 'Bob')").unwrap();

        exec_sql(&mut db, &mut session, "ROLLBACK").unwrap();
        assert!(session.txn_id.is_none());

        match exec_sql(&mut db, &mut session, "SELECT * FROM r_emp").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 0, "回滚后应该没有数据"),
            other => panic!("got {:?}", other),
        }
        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_rollback_undoes_delete() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE r_emp2 (id INT PRIMARY KEY, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO r_emp2 VALUES (1, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO r_emp2 VALUES (2, 'Bob')").unwrap();

        exec_sql(&mut db, &mut session, "BEGIN").unwrap();
        exec_sql(&mut db, &mut session, "DELETE FROM r_emp2 WHERE id = 1").unwrap();
        exec_sql(&mut db, &mut session, "ROLLBACK").unwrap();

        match exec_sql(&mut db, &mut session, "SELECT name FROM r_emp2").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 2, "回滚后两行都应该还在");
                assert!(rows.iter().any(|r| cell(&r[0]) == "Alice"), "Alice 应该被恢复");
            }
            other => panic!("got {:?}", other),
        }
        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_update_where() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE u_emp (id INT PRIMARY KEY, age INT, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO u_emp VALUES (1, 20, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO u_emp VALUES (2, 17, 'Bob')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO u_emp VALUES (3, 25, 'Carter')").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "UPDATE u_emp SET name = 'Alicia', age = 21 WHERE id = 1").unwrap();
        assert!(matches!(r, ResultSet::Affected(1)), "got {:?}", r);

        match exec_sql(&mut db, &mut session, "SELECT * FROM u_emp ORDER BY id").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 3, "UPDATE 不能改变行数");
                assert_eq!(cells(&rows[0]), vec!["1".to_string(), "21".to_string(), "Alicia".to_string()]);
                assert_eq!(cells(&rows[1]), vec!["2".to_string(), "17".to_string(), "Bob".to_string()]);
                assert_eq!(cells(&rows[2]), vec!["3".to_string(), "25".to_string(), "Carter".to_string()]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session, "UPDATE u_emp SET age = 99 WHERE id = 404").unwrap();
        assert!(matches!(r, ResultSet::Affected(0)), "got {:?}", r);

        let err = exec_sql(&mut db, &mut session, "UPDATE u_emp SET ghost = 1").unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_select_order_by() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE o_emp (id INT PRIMARY KEY, age INT, name VARCHAR(50))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o_emp VALUES (3, 25, 'Carter')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o_emp VALUES (1, 20, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o_emp VALUES (2, 20, 'Bob')").unwrap();

        match exec_sql(&mut db, &mut session, "SELECT id FROM o_emp ORDER BY id").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(cells_all(&rows), vec![
                    vec!["1".to_string()],
                    vec!["2".to_string()],
                    vec!["3".to_string()],
                ]);
            }
            other => panic!("got {:?}", other),
        }

        match exec_sql(&mut db, &mut session, "SELECT id FROM o_emp ORDER BY id DESC").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(cells_all(&rows), vec![
                    vec!["3".to_string()],
                    vec!["2".to_string()],
                    vec!["1".to_string()],
                ]);
            }
            other => panic!("got {:?}", other),
        }

        match exec_sql(&mut db, &mut session,
                       "SELECT name FROM o_emp ORDER BY age ASC, name DESC").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(cells_all(&rows), vec![
                    vec!["Bob".to_string()],
                    vec!["Alice".to_string()],
                    vec!["Carter".to_string()],
                ]);
            }
            other => panic!("got {:?}", other),
        }

        match exec_sql(&mut db, &mut session, "SELECT name FROM o_emp ORDER BY id DESC").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(cells_all(&rows), vec![
                    vec!["Carter".to_string()],
                    vec!["Bob".to_string()],
                    vec!["Alice".to_string()],
                ]);
            }
            other => panic!("got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session, "SELECT * FROM o_emp ORDER BY ghost").unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_null_roundtrip_and_is_null() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE n_emp (id INT PRIMARY KEY, name VARCHAR(50), age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO n_emp VALUES (1, 'Alice', 20)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO n_emp VALUES (2, NULL, 30)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO n_emp VALUES (3, 'Bob', NULL)").unwrap();

        match exec_sql(&mut db, &mut session, "SELECT * FROM n_emp ORDER BY id").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 3);
                assert_eq!(rows[1], vec![Some("2".into()), None, Some("30".into())]);
                assert_eq!(rows[2], vec![Some("3".into()), Some("Bob".into()), None]);
            }
            other => panic!("got {:?}", other),
        }

        match exec_sql(&mut db, &mut session, "SELECT id FROM n_emp WHERE name IS NULL").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![vec!["2".to_string()]]),
            other => panic!("got {:?}", other),
        }
        match exec_sql(&mut db, &mut session, "SELECT id FROM n_emp WHERE age IS NOT NULL ORDER BY id").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["1".to_string()],
                vec!["2".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_not_null_rejects_null() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE nn_emp (id INT PRIMARY KEY, name VARCHAR(20) NOT NULL, age INT)").unwrap();

        let err = exec_sql(&mut db, &mut session, "INSERT INTO nn_emp VALUES (1, NULL, 20)").unwrap_err();
        assert!(err.contains("NOT NULL"), "got: {}", err);

        let err = exec_sql(&mut db, &mut session, "INSERT INTO nn_emp VALUES (NULL, 'Alice', 20)").unwrap_err();
        assert!(err.contains("NOT NULL"), "got: {}", err);

        exec_sql(&mut db, &mut session, "INSERT INTO nn_emp VALUES (2, 'Bob', NULL)").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT age FROM nn_emp WHERE id = 2").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows[0][0], None),
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_three_valued_logic_where() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE t3 (id INT PRIMARY KEY, age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO t3 VALUES (1, 20)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO t3 VALUES (2, NULL)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO t3 VALUES (3, 10)").unwrap();

        let ids = |sql: &str, db: &mut Database, session: &mut Session| -> Vec<String> {
            match exec_sql(db, session, sql).unwrap() {
                ResultSet::Rows { rows, .. } => rows.iter().map(|r| cell(&r[0])).collect(),
                other => panic!("got {:?}", other),
            }
        };

        assert_eq!(ids("SELECT id FROM t3 WHERE age > 18 ORDER BY id", &mut db, &mut session),
                   vec!["1".to_string()]);
        assert_eq!(ids("SELECT id FROM t3 WHERE NOT age > 18 ORDER BY id", &mut db, &mut session),
                   vec!["3".to_string()]);
        assert!(ids("SELECT id FROM t3 WHERE age = NULL", &mut db, &mut session).is_empty());
        assert_eq!(
            ids("SELECT id FROM t3 WHERE age > 18 OR age IS NULL ORDER BY id", &mut db, &mut session),
            vec!["1".to_string(), "2".to_string()]
        );

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_update_set_null() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE u4 (id INT PRIMARY KEY, name VARCHAR(20), age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO u4 VALUES (1, 'Alice', 20)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO u4 VALUES (2, 'Bob', 30)").unwrap();

        let r = exec_sql(&mut db, &mut session, "UPDATE u4 SET name = NULL WHERE id = 1").unwrap();
        assert!(matches!(r, ResultSet::Affected(1)), "got {:?}", r);

        match exec_sql(&mut db, &mut session, "SELECT * FROM u4 ORDER BY id").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows[0], vec![Some("1".into()), None, Some("20".into())]);
                assert_eq!(rows[1], vec![Some("2".into()), Some("Bob".into()), Some("30".into())]);
            }
            other => panic!("got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session, "UPDATE u4 SET id = NULL WHERE id = 2").unwrap_err();
        assert!(err.contains("NOT NULL"), "got: {}", err);
        match exec_sql(&mut db, &mut session, "SELECT * FROM u4 ORDER BY id").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 2, "报错前不能把行删掉");
                assert_eq!(cell(&rows[1][1]), "Bob");
            }
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_order_by_null_position() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE o5 (id INT PRIMARY KEY, age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o5 VALUES (1, 20)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o5 VALUES (2, NULL)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o5 VALUES (3, 10)").unwrap();

        match exec_sql(&mut db, &mut session, "SELECT id FROM o5 ORDER BY age").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["2".to_string()],
                vec!["3".to_string()],
                vec!["1".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }
        match exec_sql(&mut db, &mut session, "SELECT id FROM o5 ORDER BY age DESC").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cell(&rows[2][0]), "2", "DESC 时 NULL 排最后"),
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_delete_where_null() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE d6 (id INT PRIMARY KEY, age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO d6 VALUES (1, 20)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO d6 VALUES (2, NULL)").unwrap();

        let r = exec_sql(&mut db, &mut session, "DELETE FROM d6 WHERE age > 18").unwrap();
        assert!(matches!(r, ResultSet::Affected(1)), "got {:?}", r);

        match exec_sql(&mut db, &mut session, "SELECT * FROM d6").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 1, "NULL 行必须活着");
                assert_eq!(rows[0], vec![Some("2".into()), None]);
            }
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_insert_column_list() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE c7 (id INT PRIMARY KEY, name VARCHAR(20), age INT)").unwrap();

        exec_sql(&mut db, &mut session, "INSERT INTO c7 (age, id) VALUES (30, 7)").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT * FROM c7").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows[0], vec![
                Some("7".into()), None, Some("30".into()),
            ]),
            other => panic!("got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session, "INSERT INTO c7 (ghost) VALUES (1)").unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);
        let err = exec_sql(&mut db, &mut session, "INSERT INTO c7 (id, id) VALUES (8, 9)").unwrap_err();
        assert!(err.contains("duplicate column"), "got: {}", err);
        let err = exec_sql(&mut db, &mut session, "INSERT INTO c7 (id, age) VALUES (8)").unwrap_err();
        assert!(err.contains("expected 2 values"), "got: {}", err);
        let err = exec_sql(&mut db, &mut session, "INSERT INTO c7 (name) VALUES ('solo')").unwrap_err();
        assert!(err.contains("NOT NULL"), "got: {}", err);

        match exec_sql(&mut db, &mut session, "SELECT id FROM c7").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![vec!["7".to_string()]]),
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_insert_multi_row() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE mr_t (id INT PRIMARY KEY, name VARCHAR(20))").unwrap();

        assert!(matches!(
            exec_sql(&mut db, &mut session,
                     "INSERT INTO mr_t VALUES (1, 'A'), (2, 'B'), (3, 'C')").unwrap(),
            ResultSet::Affected(3)
        ));

        assert!(matches!(
            exec_sql(&mut db, &mut session,
                     "INSERT INTO mr_t (name, id) VALUES ('D', 4), ('E', 5)").unwrap(),
            ResultSet::Affected(2)
        ));

        match exec_sql(&mut db, &mut session, "SELECT COUNT(*) FROM mr_t").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![vec!["5".to_string()]]),
            other => panic!("got {:?}", other),
        }

        assert_err_contains(
            exec_sql(&mut db, &mut session,
                     "INSERT INTO mr_t VALUES (6, 'F'), (1, 'dup')"),
            "Duplicate value",
        );
        match exec_sql(&mut db, &mut session, "SELECT COUNT(*) FROM mr_t").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(cells_all(&rows), vec![vec!["5".to_string()]],
                           "失败的 INSERT 不该留下半截数据");
            }
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_default_fill() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE dd (id INT PRIMARY KEY, qty INT DEFAULT 0, tag VARCHAR(10) DEFAULT 'none', note VARCHAR(10))").unwrap();

        exec_sql(&mut db, &mut session, "INSERT INTO dd (id) VALUES (1)").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT * FROM dd WHERE id = 1").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows[0], vec![
                Some("1".into()), Some("0".into()), Some("none".into()), None,
            ]),
            other => panic!("got {:?}", other),
        }

        exec_sql(&mut db, &mut session, "INSERT INTO dd (id, qty) VALUES (2, 99)").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT qty, tag FROM dd WHERE id = 2").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows[0], vec![Some("99".into()), Some("none".into())]),
            other => panic!("got {:?}", other),
        }

        exec_sql(&mut db, &mut session, "INSERT INTO dd (id, tag) VALUES (3, NULL)").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT tag FROM dd WHERE id = 3").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows[0][0], None, "显式 NULL 不应被默认值替"),
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_unique_constraint() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE uq (id INT PRIMARY KEY, code VARCHAR(20) UNIQUE)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO uq VALUES (1, 'A')").unwrap();

        let err = exec_sql(&mut db, &mut session, "INSERT INTO uq VALUES (2, 'A')").unwrap_err();
        assert!(err.contains("Duplicate"), "got: {}", err);

        exec_sql(&mut db, &mut session, "INSERT INTO uq (id) VALUES (3)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO uq (id) VALUES (4)").unwrap();

        match exec_sql(&mut db, &mut session, "SELECT id FROM uq ORDER BY id").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 3, "一行 A + 两行 NULL code"),
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_join_two_tables() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE j_users (id INT PRIMARY KEY, name VARCHAR(20))").unwrap();
        exec_sql(&mut db, &mut session,
                 "CREATE TABLE j_orders (id INT PRIMARY KEY, user_id INT, amount INT)").unwrap();

        exec_sql(&mut db, &mut session, "INSERT INTO j_users VALUES (1, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO j_users VALUES (2, 'Bob')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO j_orders VALUES (10, 1, 100)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO j_orders VALUES (11, 1, 200)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO j_orders VALUES (12, 2, 50)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO j_orders VALUES (13, 3, 70)").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "SELECT * FROM j_users JOIN j_orders ON j_users.id = j_orders.user_id").unwrap();
        match r {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec![
                    "j_users.id", "j_users.name",
                    "j_orders.id", "j_orders.user_id", "j_orders.amount",
                ]);
                assert_eq!(rows.len(), 3);
                assert_eq!(cells(&rows[0]), vec!["1", "Alice", "10", "1", "100"]);
                assert_eq!(cells(&rows[1]), vec!["1", "Alice", "11", "1", "200"]);
                assert_eq!(cells(&rows[2]), vec!["2", "Bob", "12", "2", "50"]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT j_users.name, j_orders.amount FROM j_users JOIN j_orders \
             ON j_users.id = j_orders.user_id WHERE j_orders.amount > 60 \
             ORDER BY j_orders.amount DESC").unwrap();
        match r {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["j_users.name", "j_orders.amount"]);
                assert_eq!(cells_all(&rows), vec![
                    vec!["Alice".to_string(), "200".to_string()],
                    vec!["Alice".to_string(), "100".to_string()],
                ]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session,
                           "SELECT id FROM j_users JOIN j_orders ON j_users.id = j_orders.user_id").unwrap_err();
        assert!(err.contains("ambiguous"), "got: {}", err);

        let r = exec_sql(&mut db, &mut session,
                         "SELECT amount FROM j_users JOIN j_orders ON j_users.id = j_orders.user_id").unwrap();
        match r {
            ResultSet::Rows { columns, .. } => assert_eq!(columns, vec!["j_orders.amount"]),
            other => panic!("expected Rows, got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session, "SELECT j_users.name FROM j_users").unwrap();
        match r {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["name"]);
                assert_eq!(rows.len(), 2);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session, "SELECT nope.name FROM j_users").unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_group_by_and_aggregates() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE g_sales (id INT PRIMARY KEY, dept VARCHAR(10), amount INT, note VARCHAR(10))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO g_sales VALUES (1, 'A', 100, 'x')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO g_sales VALUES (2, 'A', 200, NULL)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO g_sales VALUES (3, 'B', 50, NULL)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO g_sales VALUES (4, 'B', 70, 'y')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO g_sales VALUES (5, NULL, 30, 'z')").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "SELECT dept, COUNT(*), COUNT(note), SUM(amount), AVG(amount), MIN(amount), MAX(amount) \
             FROM g_sales GROUP BY dept ORDER BY dept").unwrap();
        match r {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec![
                    "dept".to_string(), "COUNT(*)".to_string(), "COUNT(note)".to_string(),
                    "SUM(amount)".to_string(), "AVG(amount)".to_string(),
                    "MIN(amount)".to_string(), "MAX(amount)".to_string(),
                ]);
                assert_eq!(cells(&rows[0]), vec!["NULL", "1", "1", "30", "30", "30", "30"]);
                assert_eq!(cells(&rows[1]), vec!["A", "2", "1", "300", "150", "100", "200"]);
                assert_eq!(cells(&rows[2]), vec!["B", "2", "1", "120", "60", "50", "70"]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT COUNT(*), SUM(amount) FROM g_sales WHERE id > 999").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 1);
                assert_eq!(cells(&rows[0]), vec!["0", "NULL"]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session,
                           "SELECT id, COUNT(*) FROM g_sales GROUP BY dept").unwrap_err();
        assert!(err.contains("GROUP BY"), "got: {}", err);

        let err = exec_sql(&mut db, &mut session,
                           "SELECT * FROM g_sales GROUP BY dept").unwrap_err();
        assert!(err.contains("SELECT *"), "got: {}", err);

        let r = exec_sql(&mut db, &mut session, "SELECT dept FROM g_sales GROUP BY dept").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 3, "A/B/NULL 三组"),
            other => panic!("expected Rows, got {:?}", other),
        }

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_limit() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE l_num (id INT PRIMARY KEY)").unwrap();
        for i in 1..=5 {
            exec_sql(&mut db, &mut session, &format!("INSERT INTO l_num VALUES ({})", i)).unwrap();
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT id FROM l_num ORDER BY id DESC LIMIT 2").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(cells_all(&rows), vec![
                    vec!["5".to_string()], vec!["4".to_string()],
                ], "先截断再排序会得到 1,2 —— 这就是错位");
            }
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session, "SELECT id FROM l_num LIMIT 0").unwrap();
        match r {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["id"]);
                assert_eq!(rows.len(), 0);
            }
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session, "SELECT COUNT(*) FROM l_num LIMIT 0").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 0, "聚合路径的 LIMIT 0 没生效");
            }
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_having() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE h_sales (id INT PRIMARY KEY, dept VARCHAR(10), amount INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO h_sales VALUES (1, 'A', 100)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO h_sales VALUES (2, 'A', 200)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO h_sales VALUES (3, 'B', 50)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO h_sales VALUES (4, 'C', NULL)").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "SELECT dept, SUM(amount) FROM h_sales GROUP BY dept HAVING SUM(amount) > 100").unwrap();
        match r {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["dept".to_string(), "SUM(amount)".to_string()]);
                assert_eq!(cells_all(&rows), vec![vec!["A".to_string(), "300".to_string()]]);
            }
            other => panic!("got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session,
                           "SELECT dept FROM h_sales GROUP BY dept HAVING COUNT(*) > 1").unwrap_err();
        assert!(err.contains("SELECT list"), "错误信息要说清楚限制，got: {}", err);

        let r = exec_sql(&mut db, &mut session,
                         "SELECT COUNT(*) FROM h_sales WHERE id > 999").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![vec!["0".to_string()]]),
            other => panic!("got {:?}", other),
        }
        let r = exec_sql(&mut db, &mut session,
                         "SELECT COUNT(*) FROM h_sales WHERE id > 999 HAVING COUNT(*) > 0").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 0, "空组存在，但被 HAVING 筛掉了");
            }
            other => panic!("got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session,
                           "SELECT id FROM h_sales HAVING id > 1").unwrap_err();
        assert!(err.contains("HAVING"), "got: {}", err);

        let err = exec_sql(&mut db, &mut session,
                           "SELECT dept, SUM(amount) FROM h_sales GROUP BY dept HAVING SUM(amount) > 'x'").unwrap_err();
        assert!(err.contains("cannot compare"), "错误不能被吞成 0 行，got: {}", err);

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_order_by_aggregate() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE o_agg (id INT PRIMARY KEY, dept VARCHAR(10), amount INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o_agg VALUES (1, 'A', 100)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o_agg VALUES (2, 'A', 200)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o_agg VALUES (3, 'B', 500)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO o_agg VALUES (4, 'B', 50)").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "SELECT dept, SUM(amount) FROM o_agg GROUP BY dept ORDER BY SUM(amount) DESC").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["B".to_string(), "550".to_string()],
                vec!["A".to_string(), "300".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT dept, SUM(amount) FROM o_agg GROUP BY dept ORDER BY dept DESC").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["B".to_string(), "550".to_string()],
                vec!["A".to_string(), "300".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session,
                           "SELECT dept FROM o_agg GROUP BY dept ORDER BY SUM(amount)").unwrap_err();
        assert!(err.contains("ORDER BY"), "got: {}", err);

        let err = exec_sql(&mut db, &mut session,
                           "SELECT id FROM o_agg ORDER BY SUM(amount)").unwrap_err();
        assert!(err.contains("aggregate"), "got: {}", err);

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_distinct() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE dq (id INT PRIMARY KEY, dept VARCHAR(10), amount INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO dq VALUES (1, 'A', 100)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO dq VALUES (2, 'A', 100)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO dq VALUES (3, 'A', 200)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO dq VALUES (4, 'B', 100)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO dq VALUES (5, NULL, 100)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO dq VALUES (6, NULL, 100)").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "SELECT DISTINCT dept FROM dq ORDER BY dept").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["NULL".to_string()],
                vec!["A".to_string()],
                vec!["B".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT DISTINCT dept, amount FROM dq ORDER BY dept, amount").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["NULL".to_string(), "100".to_string()],
                vec!["A".to_string(), "100".to_string()],
                vec!["A".to_string(), "200".to_string()],
                vec!["B".to_string(), "100".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT DISTINCT dept FROM dq LIMIT 2").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["A".to_string()],
                vec!["B".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session, "SELECT DISTINCT * FROM dq").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 6),
            other => panic!("got {:?}", other),
        }

        let err = exec_sql(&mut db, &mut session,
                           "SELECT DISTINCT dept FROM dq ORDER BY amount").unwrap_err();
        assert!(err.contains("select list"), "got: {}", err);

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_like_underscore() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE lk (id INT PRIMARY KEY, name VARCHAR(20))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO lk VALUES (1, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO lk VALUES (2, 'AAlice')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO lk VALUES (3, 'Alxce')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO lk VALUES (4, 'Al')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO lk VALUES (5, 'Bob')").unwrap();

        let r = exec_sql(&mut db, &mut session,
                         "SELECT name FROM lk WHERE name LIKE 'A_ice'").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["Alice".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT name FROM lk WHERE name LIKE '_ob'").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["Bob".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT name FROM lk WHERE name LIKE 'Al%ce'").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![
                vec!["Alice".to_string()],
                vec!["Alxce".to_string()],
            ]),
            other => panic!("got {:?}", other),
        }

        let r = exec_sql(&mut db, &mut session,
                         "SELECT name FROM lk WHERE name LIKE 'Al__'").unwrap();
        match r {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 0),
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }
    fn assert_err_contains(res: Result<ResultSet, String>, needle: &str) {
        match res {
            Ok(other) => panic!("expected error containing '{}', got {:?}", needle, other),
            Err(e) => assert!(e.contains(needle), "expected '{}', got: {}", needle, e),
        }
    }

    #[test]
    fn test_e2e_access_control() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE acl_t (id INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO acl_t VALUES (1)").unwrap();

        exec_sql(&mut db, &mut session, "CREATE USER alice PASSWORD 'pw123'").unwrap();

        assert_err_contains(
            exec_sql(&mut db, &mut session, "SELECT * FROM acl_t"),
            "please LOGIN first",
        );

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        assert!(matches!(
            exec_sql(&mut db, &mut session, "SELECT * FROM acl_t").unwrap(),
            ResultSet::Rows { .. }
        ));

        exec_sql(&mut db, &mut session, "CREATE USER bob PASSWORD 'pw456'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();

        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM acl_t"),
                            "permission denied: SELECT");
        assert_err_contains(exec_sql(&mut db, &mut session, "INSERT INTO acl_t VALUES (2)"),
                            "permission denied: INSERT");
        assert_err_contains(exec_sql(&mut db, &mut session, "UPDATE acl_t SET id = 9 WHERE id = 1"),
                            "permission denied: UPDATE");
        assert_err_contains(exec_sql(&mut db, &mut session, "DELETE FROM acl_t WHERE id = 1"),
                            "permission denied: DELETE");

        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE TABLE acl_x (id INT)"),
                            "admin required");

        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM __minidb_users"),
                            "cannot access internal table");

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        assert!(matches!(
            exec_sql(&mut db, &mut session, "GRANT SELECT, INSERT ON acl_t TO bob").unwrap(),
            ResultSet::Affected(2)
        ));
        assert!(matches!(
            exec_sql(&mut db, &mut session, "GRANT SELECT, INSERT ON acl_t TO bob").unwrap(),
            ResultSet::Affected(0)
        ));

        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        assert!(matches!(
            exec_sql(&mut db, &mut session, "SELECT * FROM acl_t").unwrap(),
            ResultSet::Rows { .. }
        ));
        assert!(matches!(
            exec_sql(&mut db, &mut session, "INSERT INTO acl_t VALUES (2)").unwrap(),
            ResultSet::Affected(1)
        ));
        assert_err_contains(exec_sql(&mut db, &mut session, "DELETE FROM acl_t WHERE id = 2"),
                            "permission denied: DELETE");

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        assert!(matches!(
            exec_sql(&mut db, &mut session, "REVOKE SELECT ON acl_t FROM bob").unwrap(),
            ResultSet::Affected(1)
        ));
        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM acl_t"),
                            "permission denied: SELECT");

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        assert_err_contains(
            exec_sql(&mut db, &mut session, "DELETE FROM __minidb_users WHERE username = 'bob'"),
            "cannot access internal table",
        );

        let mut anon = Session::new();
        assert_err_contains(exec_sql(&mut db, &mut anon, "LOGIN alice PASSWORD 'wrong'"),
                            "invalid username or password");

        exec_sql(&mut db, &mut session, "BEGIN").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'"),
                            "not allowed inside a transaction");
        exec_sql(&mut db, &mut session, "ROLLBACK").unwrap();

        let _ = exec_sql(&mut db, &mut session, "DROP TABLE acl_t");
        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_access_control_persists_after_reopen() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE acp_t (id INT)").unwrap();
        exec_sql(&mut db, &mut session, "CREATE USER root2 PASSWORD 'rootpw'").unwrap();
        db.shutdown().unwrap();
        drop(db);

        let mut db = Database::open_at(TEST_DB, TEST_LOG).expect("reopen");
        let mut session = Session::new();

        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM acp_t"),
                            "please LOGIN first");

        exec_sql(&mut db, &mut session, "LOGIN root2 PASSWORD 'rootpw'").unwrap();
        assert!(matches!(
            exec_sql(&mut db, &mut session, "SELECT * FROM acp_t").unwrap(),
            ResultSet::Rows { .. }
        ));

        let _ = exec_sql(&mut db, &mut session, "DROP TABLE acp_t");
        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_bootstrap_requires_localhost() {
        let _guard = db_lock();
        let mut db = open_test_db();

        let mut remote = Session::new();
        remote.peer_is_local = false;

        assert_err_contains(exec_sql(&mut db, &mut remote, "CREATE TABLE r_t (id INT)"),
                            "bootstrap must come from localhost");
        assert_err_contains(exec_sql(&mut db, &mut remote, "CREATE USER eve PASSWORD 'x'"),
                            "bootstrap must come from localhost");

        let mut local = Session::new();
        exec_sql(&mut db, &mut local, "CREATE USER root3 PASSWORD 'rootpw'").unwrap();

        assert_err_contains(exec_sql(&mut db, &mut remote, "CREATE TABLE r_t (id INT)"),
                            "please LOGIN first");

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_view_basic() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE v_t (id INT PRIMARY KEY, name VARCHAR(20), age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO v_t VALUES (1, '张三', 20)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO v_t VALUES (2, '李四', 15)").unwrap();
        exec_sql(&mut db, &mut session,
                 "CREATE VIEW adults AS SELECT id, name FROM v_t WHERE age >= 18").unwrap();

        match exec_sql(&mut db, &mut session, "SELECT * FROM adults").unwrap() {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["id".to_string(), "name".to_string()]);
                assert_eq!(cells_all(&rows),
                           vec![vec!["1".to_string(), "张三".to_string()]]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        match exec_sql(&mut db, &mut session, "SELECT * FROM adults WHERE id = 2").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 0),
            other => panic!("expected Rows, got {:?}", other),
        }

        match exec_sql(&mut db, &mut session, "SELECT adults.id FROM adults").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("expected Rows, got {:?}", other),
        }

        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT age FROM adults"),
                            "not found in view");

        match exec_sql(&mut db, &mut session, "SELECT * FROM v_t").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 2),
            other => panic!("expected Rows, got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_view_rejects_invalid_definitions() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE vr_t (id INT PRIMARY KEY, name VARCHAR(20))").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW vr_v AS SELECT id FROM vr_t").unwrap();

        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_a AS SELECT * FROM vr_t LIMIT 1"),
                            "does not support LIMIT");
        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_b AS SELECT * FROM vr_t GROUP BY id"),
                            "GROUP BY");
        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_c AS SELECT * FROM vr_t ORDER BY id"),
                            "does not support ORDER BY");
        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_d AS SELECT DISTINCT id FROM vr_t"),
                            "does not support DISTINCT");

        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_e AS SELECT * FROM vr_v"),
                            "based on another view");
        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_f AS SELECT * FROM nosuch_t"),
                            "does not exist");
        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_g AS SELECT ghost FROM vr_t"),
                            "not found");
        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_t AS SELECT id FROM vr_t"),
                            "already exists");
        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW vr_v AS SELECT id FROM vr_t"),
                            "already exists");

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_create_table_rejects_view_name() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE nst_t (id INT PRIMARY KEY, name VARCHAR(20))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO nst_t VALUES (1, 'a')").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW nst_v AS SELECT id, name FROM nst_t").unwrap();

        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE TABLE nst_v (id INT)"),
                            "is a view, use DROP VIEW");

        match exec_sql(&mut db, &mut session, "SELECT * FROM nst_v").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("expected Rows, got {:?}", other),
        }

        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE VIEW nst_t AS SELECT id FROM nst_t"),
                            "already exists");

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_drop_view_frees_the_name_for_table() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE fr_t (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW fr_v AS SELECT id FROM fr_t").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "CREATE TABLE fr_v (id INT)"),
                            "is a view");

        exec_sql(&mut db, &mut session, "DROP VIEW fr_v").unwrap();
        exec_sql(&mut db, &mut session, "CREATE TABLE fr_v (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO fr_v VALUES (7)").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT * FROM fr_v").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("expected Rows, got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_view_acl_base_and_view_level() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE aclv_t (id INT PRIMARY KEY, secret VARCHAR(20))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO aclv_t VALUES (1, 's3cret')").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW aclv_v AS SELECT * FROM aclv_t").unwrap();

        exec_sql(&mut db, &mut session, "CREATE USER alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "CREATE USER bob PASSWORD 'pw456'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();

        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM aclv_v"),
                            "permission denied: SELECT");

        assert_err_contains(exec_sql(&mut db, &mut session, "INSERT INTO aclv_v VALUES (2, 'x')"),
                            "read-only");

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "GRANT SELECT ON aclv_t TO bob").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT * FROM aclv_v").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("expected Rows, got {:?}", other),
        }

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "REVOKE SELECT ON aclv_t FROM bob").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM aclv_v"),
                            "permission denied: SELECT");

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "GRANT SELECT ON aclv_v TO bob").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT * FROM aclv_v").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("expected Rows, got {:?}", other),
        }
        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "GRANT INSERT ON aclv_v TO bob"),
                            "only SELECT can be granted");

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_view_grant_without_base_priv() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE vg_t (id INT PRIMARY KEY, name VARCHAR(20))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO vg_t VALUES (1, '甲')").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO vg_t VALUES (2, '乙')").unwrap();
        exec_sql(&mut db, &mut session,
                 "CREATE VIEW vg_v AS SELECT id, name FROM vg_t WHERE id = 1").unwrap();

        exec_sql(&mut db, &mut session, "CREATE USER alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "CREATE USER bob PASSWORD 'pw456'").unwrap();
        exec_sql(&mut db, &mut session, "GRANT SELECT ON vg_v TO bob").unwrap();

        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT * FROM vg_v").unwrap() {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["id".to_string(), "name".to_string()]);
                assert_eq!(rows.len(), 1);
            }
            other => panic!("expected Rows, got {:?}", other),
        }
        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM vg_t"),
                            "permission denied: SELECT on table 'vg_t'");
        assert_err_contains(exec_sql(&mut db, &mut session, "INSERT INTO vg_t VALUES (3, '丙')"),
                            "permission denied: INSERT on table 'vg_t'");

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_view_grant_rejects_write_and_unknown() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE vw_t (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW vw_v AS SELECT id FROM vw_t").unwrap();
        exec_sql(&mut db, &mut session, "CREATE USER alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();

        assert_err_contains(exec_sql(&mut db, &mut session, "GRANT INSERT ON vw_v TO alice"),
                            "only SELECT can be granted");
        assert_err_contains(exec_sql(&mut db, &mut session, "GRANT UPDATE ON vw_v TO alice"),
                            "only SELECT can be granted");
        assert_err_contains(exec_sql(&mut db, &mut session, "GRANT DELETE ON vw_v TO alice"),
                            "only SELECT can be granted");
        assert_err_contains(exec_sql(&mut db, &mut session, "GRANT SELECT ON vw_nosuch TO alice"),
                            "does not exist");
        exec_sql(&mut db, &mut session, "GRANT INSERT ON vw_t TO alice").unwrap();
        exec_sql(&mut db, &mut session, "GRANT SELECT ON vw_v TO alice").unwrap();

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_drop_view_clears_grants() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE vd_t (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO vd_t VALUES (1)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO vd_t VALUES (2)").unwrap();
        exec_sql(&mut db, &mut session,
                 "CREATE VIEW vd_v AS SELECT id FROM vd_t WHERE id = 1").unwrap();

        exec_sql(&mut db, &mut session, "CREATE USER alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "CREATE USER bob PASSWORD 'pw456'").unwrap();
        exec_sql(&mut db, &mut session, "GRANT SELECT ON vd_v TO bob").unwrap();

        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT * FROM vd_v").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("expected Rows, got {:?}", other),
        }

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "DROP VIEW vd_v").unwrap();
        exec_sql(&mut db, &mut session,
                 "CREATE VIEW vd_v AS SELECT id FROM vd_t WHERE id = 2").unwrap();

        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM vd_v"),
                            "permission denied: SELECT");

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_view_grant_revoke_takes_effect() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE vr2_t (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO vr2_t VALUES (1)").unwrap();
        exec_sql(&mut db, &mut session,
                 "CREATE VIEW vr2_v AS SELECT id FROM vr2_t").unwrap();

        exec_sql(&mut db, &mut session, "CREATE USER alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "CREATE USER bob PASSWORD 'pw456'").unwrap();
        exec_sql(&mut db, &mut session, "GRANT SELECT ON vr2_v TO bob").unwrap();

        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT * FROM vr2_v").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("expected Rows, got {:?}", other),
        }

        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut db, &mut session, "REVOKE SELECT ON vr2_v FROM bob").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM vr2_v"),
                            "permission denied: SELECT");

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_view_persists_after_reopen() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE vp_t (id INT PRIMARY KEY, name VARCHAR(20))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO vp_t VALUES (1, 'Alice')").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW vp_v AS SELECT name FROM vp_t").unwrap();
        db.shutdown().unwrap();
        drop(db);

        let mut db = Database::open_at(TEST_DB, TEST_LOG).expect("reopen");
        let mut session = Session::new();
        match exec_sql(&mut db, &mut session, "SELECT * FROM vp_v").unwrap() {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["name".to_string()]);
                assert_eq!(cells_all(&rows), vec![vec!["Alice".to_string()]]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_view_invalid_after_base_table_dropped() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE TABLE vd_t (id INT PRIMARY KEY)").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW vd_v AS SELECT id FROM vd_t").unwrap();
        exec_sql(&mut db, &mut session, "DROP TABLE vd_t").unwrap();

        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM vd_v"),
                            "is invalid");

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_update_in_place() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE up_t (id INT PRIMARY KEY, name VARCHAR(20), age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO up_t VALUES (1, 'Alice', 20)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO up_t VALUES (2, 'Bob', 30)").unwrap();

        let before_ids: Vec<RowId> = db.open_table("up_t").unwrap()
            .scan_all().unwrap().iter().map(|(id, _)| *id).collect();
        assert!(matches!(
            exec_sql(&mut db, &mut session, "UPDATE up_t SET age = 21 WHERE id = 1").unwrap(),
            ResultSet::Affected(1)
        ));
        let after_ids: Vec<RowId> = db.open_table("up_t").unwrap()
            .scan_all().unwrap().iter().map(|(id, _)| *id).collect();
        assert_eq!(before_ids, after_ids, "原地修改不该改变行的物理位置");

        match exec_sql(&mut db, &mut session, "SELECT age FROM up_t WHERE id = 1").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![vec!["21".to_string()]]),
            other => panic!("expected Rows, got {:?}", other),
        }

        assert_eq!(db.open_table("up_t").unwrap().scan_all().unwrap().len(), 2);

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_update_grow_falls_back() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE ug_t (id INT PRIMARY KEY, name VARCHAR(20))").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO ug_t VALUES (1, 'Bob')").unwrap();

        assert!(matches!(
            exec_sql(&mut db, &mut session, "UPDATE ug_t SET name = 'Bobby' WHERE id = 1").unwrap(),
            ResultSet::Affected(1)
        ));
        assert!(matches!(
            exec_sql(&mut db, &mut session, "UPDATE ug_t SET name = 'Bo' WHERE id = 1").unwrap(),
            ResultSet::Affected(1)
        ));

        match exec_sql(&mut db, &mut session, "SELECT * FROM ug_t").unwrap() {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["id".to_string(), "name".to_string()]);
                assert_eq!(cells_all(&rows), vec![vec!["1".to_string(), "Bo".to_string()]]);
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let _ = db.shutdown();
    }

    #[test]
    fn test_e2e_update_rollback() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE ur_t (id INT PRIMARY KEY, age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO ur_t VALUES (1, 20)").unwrap();

        exec_sql(&mut db, &mut session, "BEGIN").unwrap();
        exec_sql(&mut db, &mut session, "UPDATE ur_t SET age = 99 WHERE id = 1").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT age FROM ur_t").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![vec!["99".to_string()]]),
            other => panic!("got {:?}", other),
        }
        exec_sql(&mut db, &mut session, "ROLLBACK").unwrap();

        match exec_sql(&mut db, &mut session, "SELECT age FROM ur_t").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(cells_all(&rows), vec![vec!["20".to_string()]], "ROLLBACK 必须还原");
            }
            other => panic!("got {:?}", other),
        }

        let _ = db.shutdown();
    }

    const MULTI_DIR: &str = "./data/test_multi";
    const MULTI_DB: &str = "./data/test_multi/main.db";
    const MULTI_LOG: &str = "./data/test_multi/main.log";
    const SHOP_DB: &str = "./data/test_multi/shop.db";
    const SHOP_LOG: &str = "./data/test_multi/shop.log";

    fn exec_sql_with(
        db: &mut Database,
        accounts: &mut Database,
        session: &mut Session,
        sql: &str,
    ) -> Result<ResultSet, String> {
        let tokens = Lexer::new(sql).tokenize()?;
        let stmt = Parser::new(tokens).parse()?;
        execute(stmt, db, Some(accounts), session)
    }

    #[test]
    fn test_e2e_multi_database() {
        let _guard = db_lock();
        let _ = std::fs::remove_dir_all(MULTI_DIR);

        let mut main_db = Database::open_at(MULTI_DB, MULTI_LOG).expect("open main");
        let mut session = Session::new();

        exec_sql(&mut main_db, &mut session, "CREATE USER alice PASSWORD 'pw123'").unwrap();
        exec_sql(&mut main_db, &mut session, "LOGIN alice PASSWORD 'pw123'").unwrap();

        assert_err_contains(
            exec_sql(&mut main_db, &mut session, "CREATE DATABASE __minidb_x"),
            "reserved",
        );

        exec_sql(&mut main_db, &mut session, "CREATE DATABASE shop").unwrap();
        assert!(std::path::Path::new(SHOP_DB).exists(), "shop.db 应该被创建");
        assert!(std::path::Path::new(SHOP_LOG).exists(), "shop.log 应该被创建");
        assert_err_contains(
            exec_sql(&mut main_db, &mut session, "CREATE DATABASE shop"),
            "already exists",
        );

        exec_sql(&mut main_db, &mut session, "USE shop").unwrap();
        assert_err_contains(
            exec_sql(&mut main_db, &mut session, "USE nosuch"),
            "does not exist",
        );
        assert!(!std::path::Path::new("./data/test_multi/nosuch.db").exists());
        session.current_db = None;

        exec_sql(&mut main_db, &mut session, "BEGIN").unwrap();
        assert_err_contains(
            exec_sql(&mut main_db, &mut session, "USE shop"),
            "not allowed inside a transaction",
        );
        exec_sql(&mut main_db, &mut session, "ROLLBACK").unwrap();

        let mut shop = Database::open_at(SHOP_DB, SHOP_LOG).expect("open shop");
        let mut shop_session = Session::new();
        shop_session.current_db = Some("shop".to_string());

        assert_err_contains(
            exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "SELECT * FROM t"),
            "please LOGIN first",
        );

        exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "CREATE TABLE t (id INT)").unwrap();
        exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "INSERT INTO t VALUES (7)").unwrap();

        assert_err_contains(
            exec_sql(&mut main_db, &mut session, "SELECT * FROM t"),
            "not found",
        );

        exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "CREATE USER bob PASSWORD 'pw456'").unwrap();
        match exec_sql(&mut main_db, &mut session, "SELECT username FROM __minidb_users").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(rows.len(), 2, "alice + bob"),
            other => panic!("got {:?}", other),
        }

        exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        assert_err_contains(
            exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "SELECT * FROM t"),
            "permission denied: SELECT",
        );

        exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "LOGIN alice PASSWORD 'pw123'").unwrap();
        assert!(matches!(
            exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "GRANT SELECT ON t TO bob").unwrap(),
            ResultSet::Affected(1)
        ));
        exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "LOGIN bob PASSWORD 'pw456'").unwrap();
        assert!(matches!(
            exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "SELECT * FROM t").unwrap(),
            ResultSet::Rows { .. }
        ));

        exec_sql(&mut main_db, &mut session, "CREATE TABLE t (id INT)").unwrap();
        exec_sql(&mut main_db, &mut session, "INSERT INTO t VALUES (9)").unwrap();
        let mut main_bob = Session::new();
        exec_sql(&mut main_db, &mut main_bob, "LOGIN bob PASSWORD 'pw456'").unwrap();
        assert_err_contains(
            exec_sql(&mut main_db, &mut main_bob, "SELECT * FROM t"),
            "permission denied: SELECT",
        );

        assert_err_contains(
            exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "CREATE TABLE u2 (id INT)"),
            "admin required",
        );
        assert_err_contains(
            exec_sql_with(&mut shop, &mut main_db, &mut shop_session, "CREATE DATABASE other"),
            "admin required",
        );
        assert!(!std::path::Path::new("./data/test_multi/other.db").exists());

        shop.shutdown().unwrap();
        drop(shop);

        let mut shop2 = Database::open_at(SHOP_DB, SHOP_LOG).expect("reopen shop");
        let mut s2 = Session::new();
        exec_sql_with(&mut shop2, &mut main_db, &mut s2, "LOGIN alice PASSWORD 'pw123'").unwrap();
        match exec_sql_with(&mut shop2, &mut main_db, &mut s2, "SELECT * FROM t").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(rows.len(), 1);
                assert_eq!(cell(&rows[0][0]), "7");
            }
            other => panic!("got {:?}", other),
        }

        let _ = shop2.shutdown();
        drop(shop2);
        let _ = main_db.shutdown();
        drop(main_db);
        let _ = std::fs::remove_dir_all(MULTI_DIR);
    }
    #[test]
    fn test_e2e_drop_user() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "CREATE USER alice PASSWORD 'pw'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN alice PASSWORD 'pw'").unwrap();
        exec_sql(&mut db, &mut session, "CREATE TABLE du_t (id INT)").unwrap();
        exec_sql(&mut db, &mut session, "CREATE USER bob PASSWORD 'pw2'").unwrap();
        exec_sql(&mut db, &mut session, "GRANT SELECT ON du_t TO bob").unwrap();

        assert_err_contains(exec_sql(&mut db, &mut session, "DROP USER alice"), "logged in as");
        assert_err_contains(exec_sql(&mut db, &mut session, "DROP USER nosuch"), "does not exist");

        exec_sql(&mut db, &mut session, "DROP USER bob").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT username FROM __minidb_privs").unwrap() {
            ResultSet::Rows { rows, .. } => assert!(rows.is_empty(), "bob 的授权应被清空"),
            other => panic!("got {:?}", other),
        }

        exec_sql(&mut db, &mut session, "CREATE USER bob PASSWORD 'pw3'").unwrap();
        exec_sql(&mut db, &mut session, "LOGIN bob PASSWORD 'pw3'").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM du_t"),
                            "permission denied");

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_drop_view() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session,
                 "CREATE TABLE dv_t (id INT PRIMARY KEY, age INT)").unwrap();
        exec_sql(&mut db, &mut session, "INSERT INTO dv_t VALUES (1, 20)").unwrap();
        exec_sql(&mut db, &mut session, "CREATE VIEW dv_v AS SELECT id FROM dv_t").unwrap();

        match exec_sql(&mut db, &mut session, "SELECT * FROM dv_v").unwrap() {
            ResultSet::Rows { rows, .. } => assert_eq!(cells_all(&rows), vec![vec!["1".to_string()]]),
            other => panic!("got {:?}", other),
        }

        exec_sql(&mut db, &mut session, "DROP VIEW dv_v").unwrap();
        match exec_sql(&mut db, &mut session, "SELECT id FROM dv_t").unwrap() {
            ResultSet::Rows { rows, .. } => {
                assert_eq!(cells_all(&rows), vec![vec!["1".to_string()]], "基表不该被牵连")
            }
            other => panic!("got {:?}", other),
        }

        assert_err_contains(exec_sql(&mut db, &mut session, "SELECT * FROM dv_v"),
                            "not found");
        assert_err_contains(exec_sql(&mut db, &mut session, "DROP VIEW dv_v"),
                            "view 'dv_v' does not exist");

        exec_sql(&mut db, &mut session, "CREATE VIEW dv_v2 AS SELECT id FROM dv_t").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "DROP TABLE dv_v2"),
                            "use DROP VIEW");

        let _ = db.shutdown();
    }
    #[test]
    fn test_e2e_drop_database_intent() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        exec_sql(&mut db, &mut session, "BEGIN").unwrap();
        assert_err_contains(exec_sql(&mut db, &mut session, "DROP DATABASE ddx"),
                            "inside a transaction");
        exec_sql(&mut db, &mut session, "ROLLBACK").unwrap();

        session.current_db = Some("test_executor".to_string());
        assert_err_contains(exec_sql(&mut db, &mut session, "DROP DATABASE test_executor"),
                            "cannot drop the database you are using");
        session.current_db = None;

        exec_sql(&mut db, &mut session, "DROP DATABASE ddx").unwrap();
        assert_eq!(session.pending_drop_db.as_deref(), Some("ddx"));

        let _ = db.shutdown();
    }

    #[test]
    fn test_show_databases_sets_pending() {
        let _guard = db_lock();
        let mut db = open_test_db();
        let mut session = Session::new();

        // 普通语句不应置位
        let _ = exec_sql(&mut db, &mut session, "SHOW TABLES").unwrap();
        assert!(!session.pending_show_databases);

        // SHOW DATABASES 只给空的表头，清单留给服务器层用 DbRegistry 填
        let rs = exec_sql(&mut db, &mut session, "SHOW DATABASES").unwrap();
        assert!(session.pending_show_databases);
        match rs {
            ResultSet::Rows { columns, rows } => {
                assert_eq!(columns, vec!["database".to_string()]);
                assert!(rows.is_empty());
            }
            other => panic!("expected Rows, got {:?}", other),
        }

        let _ = db.shutdown();
    }
}
