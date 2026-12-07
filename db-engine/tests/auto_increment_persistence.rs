//! 行数持久化与自增列重启后的连续性。
//!
//! 回归的是这个缺陷：`insert_raw` 只在「当前页满了、开新页」那条分支里
//! 把 record_count 写进 Catalog，普通插入只加内存计数。结果表里明明有 3 行，
//! Catalog 里记的是 0；重启后 `from_meta` 拿 `record_count + 1` 当自增起点，
//! 又从 1 开始发号，撞上主键。
//!
//! 去掉 `insert_raw` 里的 `catalog.set_record_count(...)` 这一行，本用例会红。

use db_engine::database::Database;
use db_engine::row::RowBuilder;
use db_engine::table::Column;

fn tmp_paths() -> (String, String) {
    let dir = "./target/tmp-autoinc-persist";
    std::fs::create_dir_all(dir).unwrap();
    let d = format!("{}/t.db", dir);
    let l = format!("{}/t.log", dir);
    let _ = std::fs::remove_file(&d);
    let _ = std::fs::remove_file(&l);
    (d, l)
}

fn row(n: &str) -> db_engine::row::Row {
    RowBuilder::new().put_int(0).put_varchar(n).unwrap().build()
}

/// 从一条记录的字节里取出第 0 列（INT）的值。
/// 行格式：[bitmap_len u8][bitmap][col0 4字节][...]，本例两列都没有 NULL。
fn first_int(rec: &db_engine::record::Record) -> u32 {
    let d = rec.data();
    u32::from_le_bytes(d[2..6].try_into().unwrap())
}

#[test]
fn record_count_survives_restart_and_auto_increment_continues() {
    let (dbp, logp) = tmp_paths();

    {
        let mut db = Database::open_at(&dbp, &logp).unwrap();
        db.create_table(
            "t",
            vec![
                Column::int("id").primary_key().auto_increment(),
                Column::varchar("n", 20),
            ],
            Vec::new(),
        )
        .unwrap();
        let mut t = db.open_table("t").unwrap();
        for s in ["a", "b", "c"] {
            db.insert(&mut t, row(s)).unwrap();
        }
        assert_eq!(t.record_count(), 3);
        db.shutdown().unwrap();
    }

    let mut db = Database::open_at(&dbp, &logp).unwrap();
    assert_eq!(
        db.get_table_meta("t").unwrap().record_count,
        3,
        "Catalog 里的 record_count 没有跟着插入更新"
    );

    let mut t = db.open_table("t").unwrap();
    db.insert(&mut t, row("d")).unwrap();

    let ids: Vec<u32> = t
        .scan_all()
        .unwrap()
        .iter()
        .map(|(_, rec)| first_int(rec))
        .collect();
    assert_eq!(ids, vec![1, 2, 3, 4], "重启后自增号没有接着 3 往下走");

    db.shutdown().unwrap();
    let _ = std::fs::remove_file(&dbp);
    let _ = std::fs::remove_file(&logp);
}
