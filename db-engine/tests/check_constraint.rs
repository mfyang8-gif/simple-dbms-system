//! CHECK 约束的端到端测试。
//!
//! 覆盖四件事：
//!   1. 建表能写进去（列级写法、表级跨列写法）
//!   2. 插入违规被拒，且失败后表里不留半条数据
//!   3. UPDATE 也受约束，且违规时整条语句不生效
//!   4. 约束能落盘、重启后仍然生效
//!
//! 每个测试用独立的 .db 文件，互不干扰，也不碰生产库 ./data/db.db。

use db_engine::database::Database;
use db_engine::sql::{run_sql, ResultSet, Session};

/// 开一个只属于当前测试的库
fn open(name: &str) -> (Database, Session) {
    let _ = std::fs::create_dir_all("./data");
    let db_path = format!("./data/test_check_{}.db", name);
    let log_path = format!("./data/test_check_{}.log", name);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&log_path);
    let db = Database::open_at(&db_path, &log_path).expect("open test db");
    (db, Session::new())
}

fn exec(db: &mut Database, s: &mut Session, sql: &str) -> Result<ResultSet, String> {
    run_sql(sql, db, None, s)
}

/// 期望成功；失败直接 panic，把 SQL 和真实错误一起打出来
fn ok(db: &mut Database, s: &mut Session, sql: &str) {
    if let Err(e) = exec(db, s, sql) {
        panic!("期望成功，实际失败：{}\n错误：{}", sql, e);
    }
}

/// 期望失败，返回错误文本
fn err(db: &mut Database, s: &mut Session, sql: &str) -> String {
    match exec(db, s, sql) {
        Ok(_) => panic!("期望失败，实际成功：{}", sql),
        Err(e) => e,
    }
}

/// 查询结果 → Vec<Vec<String>>，NULL 写成 "NULL"
fn query(db: &mut Database, s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    match exec(db, s, sql).unwrap_or_else(|e| panic!("查询失败：{}\n{}", sql, e)) {
        ResultSet::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|c| c.clone().unwrap_or_else(|| "NULL".into())).collect())
            .collect(),
        other => panic!("期望结果集，实际是 {:?}", other),
    }
}

// ==================== 1. 列级写法 ====================

#[test]
fn column_level_check_accepts_valid_and_rejects_invalid() {
    let (mut db, mut s) = open("col_level");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, age INT CHECK (age >= 18))");

    ok(&mut db, &mut s, "INSERT INTO t VALUES (1, 20)");
    ok(&mut db, &mut s, "INSERT INTO t VALUES (2, 18)");   // 边界值要能过

    let e = err(&mut db, &mut s, "INSERT INTO t VALUES (3, 17)");
    assert!(e.contains("CHECK constraint violated"), "错误信息不对：{}", e);

    // 被拒的那行不能留下任何痕迹
    let rows = query(&mut db, &mut s, "SELECT COUNT(*) FROM t");
    assert_eq!(rows[0][0], "2");
}

// ==================== 2. 表级跨列 ====================

#[test]
fn table_level_check_can_reference_two_columns() {
    let (mut db, mut s) = open("cross_col");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, lo INT, hi INT, CHECK (lo <= hi))");

    ok(&mut db, &mut s, "INSERT INTO t VALUES (1, 5, 10)");
    ok(&mut db, &mut s, "INSERT INTO t VALUES (2, 7, 7)");   // 相等也满足 <=

    let e = err(&mut db, &mut s, "INSERT INTO t VALUES (3, 10, 5)");
    assert!(e.contains("CHECK constraint violated"), "错误信息不对：{}", e);
}

// ==================== 3. AND / OR ====================

#[test]
fn check_supports_and() {
    let (mut db, mut s) = open("and");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, CHECK (a > 0 AND b > 0))");

    ok(&mut db, &mut s, "INSERT INTO t VALUES (1, 1, 1)");
    err(&mut db, &mut s, "INSERT INTO t VALUES (2, 1, 0)");
    err(&mut db, &mut s, "INSERT INTO t VALUES (3, 0, 1)");
}

#[test]
fn check_supports_or() {
    let (mut db, mut s) = open("or");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, CHECK (a = 1 OR b = 1))");

    ok(&mut db, &mut s, "INSERT INTO t VALUES (1, 1, 9)");
    ok(&mut db, &mut s, "INSERT INTO t VALUES (2, 9, 1)");
    err(&mut db, &mut s, "INSERT INTO t VALUES (3, 9, 9)");
}

// ==================== 4. NULL 语义 ====================

#[test]
fn null_makes_check_unknown_and_is_allowed() {
    let (mut db, mut s) = open("null");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, age INT CHECK (age >= 18))");

    // age = NULL → 比较结果是 unknown，SQL 标准把 unknown 当通过
    ok(&mut db, &mut s, "INSERT INTO t VALUES (1, NULL)");

    let rows = query(&mut db, &mut s, "SELECT age FROM t");
    assert_eq!(rows[0][0], "NULL");
}

// ==================== 5. UPDATE ====================

#[test]
fn update_violating_check_is_rejected_and_data_unchanged() {
    let (mut db, mut s) = open("update");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, age INT CHECK (age <= 100))");
    ok(&mut db, &mut s, "INSERT INTO t VALUES (1, 50)");

    let e = err(&mut db, &mut s, "UPDATE t SET age = 200 WHERE id = 1");
    assert!(e.contains("CHECK constraint violated"), "错误信息不对：{}", e);

    // 整条语句不生效：值还是 50
    let rows = query(&mut db, &mut s, "SELECT age FROM t WHERE id = 1");
    assert_eq!(rows[0][0], "50");

    // 合法更新照样能走
    ok(&mut db, &mut s, "UPDATE t SET age = 99 WHERE id = 1");
    let rows = query(&mut db, &mut s, "SELECT age FROM t WHERE id = 1");
    assert_eq!(rows[0][0], "99");
}

/// 一批行里有一行违规，整批都不该落盘（不是"前面几行改了、后面报错"）
#[test]
fn update_batch_is_all_or_nothing() {
    let (mut db, mut s) = open("update_batch");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, age INT, CHECK (age <= 100))");
    ok(&mut db, &mut s, "INSERT INTO t VALUES (1, 10)");
    ok(&mut db, &mut s, "INSERT INTO t VALUES (2, 20)");

    // 把两行都设成 200：第 1 行就该被拦，第 2 行也不许动
    err(&mut db, &mut s, "UPDATE t SET age = 200");

    let rows = query(&mut db, &mut s, "SELECT id, age FROM t ORDER BY id");
    assert_eq!(rows, vec![
        vec!["1".to_string(), "10".to_string()],
        vec!["2".to_string(), "20".to_string()],
    ]);
}

// ==================== 6. 重启后仍然生效 ====================

#[test]
fn check_survives_restart() {
    let _ = std::fs::create_dir_all("./data");
    let db_path = "./data/test_check_restart.db";
    let log_path = "./data/test_check_restart.log";
    let _ = std::fs::remove_file(db_path);
    let _ = std::fs::remove_file(log_path);

    {
        let mut db = Database::open_at(db_path, log_path).expect("open");
        let mut s = Session::new();
        ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, age INT CHECK (age >= 18))");
        ok(&mut db, &mut s, "INSERT INTO t VALUES (1, 30)");
        db.shutdown().expect("shutdown");
    }

    // 重新打开：约束要从 Catalog 里读回来，并重新解析成 AST
    let mut db = Database::open_at(db_path, log_path).expect("reopen");
    let mut s = Session::new();
    ok(&mut db, &mut s, "INSERT INTO t VALUES (2, 20)");
    let e = err(&mut db, &mut s, "INSERT INTO t VALUES (3, 10)");
    assert!(e.contains("CHECK constraint violated"), "重启后约束失效：{}", e);
}

// ==================== 7. 字符串比较按字典序 ====================

#[test]
fn varchar_check_compares_lexicographically() {
    let (mut db, mut s) = open("varchar");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, code VARCHAR(20) CHECK (code > 'apple'))");

    ok(&mut db, &mut s, "INSERT INTO t VALUES (1, 'banana')");

    // 'aardvark' < 'apple'（第二个字符 a < p），应该被拒
    let e = err(&mut db, &mut s, "INSERT INTO t VALUES (2, 'aardvark')");
    assert!(e.contains("CHECK constraint violated"), "字符串比较没按字典序：{}", e);
}

// ==================== 8. 建表期拒绝非法条件 ====================

#[test]
fn aggregate_in_check_is_rejected_at_parse_time() {
    let (mut db, mut s) = open("agg");
    let e = err(&mut db, &mut s, "CREATE TABLE t (id INT, CHECK (SUM(id) > 0))");
    assert!(e.contains("aggregate"), "错误信息不对：{}", e);
}

#[test]
fn unknown_column_in_check_is_rejected_at_create_time() {
    let (mut db, mut s) = open("unknown_col");
    let e = err(&mut db, &mut s, "CREATE TABLE t (id INT, CHECK (nope > 0))");
    assert!(e.contains("unknown column"), "错误信息不对：{}", e);
    assert!(e.contains("nope"), "错误信息应指出是哪一列：{}", e);
}

// ==================== 9. 错误信息带上原条件 ====================

#[test]
fn error_message_contains_the_condition_text() {
    let (mut db, mut s) = open("msg");
    ok(&mut db, &mut s, "CREATE TABLE t (id INT PRIMARY KEY, age INT CHECK (age >= 18))");

    let e = err(&mut db, &mut s, "INSERT INTO t VALUES (1, 1)");
    assert!(e.contains("age >= 18"), "错误信息里应能看到原条件：{}", e);
}
