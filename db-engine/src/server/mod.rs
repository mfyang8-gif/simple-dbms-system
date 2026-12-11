use std::io::{self, Write};

use crate::database::DbRegistry;
use crate::sql::{run_sql, ResultSet, Session};
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

/// 监听地址并为每条连接起线程
pub fn run_server(reg: DbRegistry, addr: &str) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    println!("MiniDB listening on {}", listener.local_addr()?);

    let reg = Arc::new(Mutex::new(reg));

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let reg = Arc::clone(&reg);
                thread::spawn(move || {
                    if let Err(e) = handle_client(stream, reg) {
                        eprintln!("client error: {}", e);
                    }
                });
            }
            Err(e) => eprintln!("accept failed: {}", e),
        }
    }
    Ok(())
}

/// 处理一条连接的请求应答循环
fn handle_client(stream: TcpStream, reg: Arc<Mutex<DbRegistry>>) -> std::io::Result<()> {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "?".to_string());
    println!("[+] client connected: {}", peer);

    let peer_is_local = stream.peer_addr()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(false);

    let mut writer = stream.try_clone()?;
    let reader = BufReader::new(stream);
    let mut session = Session::new();
    session.peer_is_local = peer_is_local;

    for line in reader.lines() {
        let line = line?;
        let sql = line.trim();

        if sql.is_empty() {
            let _ = writer.write_all(b"OK 0\n");
            let _ = writer.flush();
            continue;
        }
        if sql.eq_ignore_ascii_case("quit") {
            let _ = writer.write_all(b"OK 0\n");
            let _ = writer.flush();
            break;
        }
        let response = {
            let mut guard = reg.lock().unwrap();

            let outcome = match guard.resolve(session.current_db.as_deref()) {
                Ok((db, accounts)) => run_sql(sql, db, accounts, &mut session),
                Err(e) => Err(e),
            };

            let outcome = match outcome {
                Ok(rs) => {
                    // SHOW DATABASES 的清单在 DbRegistry 里，这里补上
                    let rs = if session.pending_show_databases {
                        session.pending_show_databases = false;
                        ResultSet::Rows {
                            columns: vec!["database".into()],
                            rows: guard
                                .list_databases()
                                .into_iter()
                                .map(|n| vec![Some(n)])
                                .collect(),
                        }
                    } else {
                        rs
                    };
                    match session.pending_drop_db.take() {
                        Some(name) => guard.drop_db(&name).map(|_| format_result(&rs)),
                        None => Ok(format_result(&rs)),
                    }
                }
                Err(e) => Err(e),
            };

            match outcome {
                Ok(text) => text,
                Err(e) => format!("ERR {}", escape_value(&e)),
            }
        };

        writer.write_all(response.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }

    if session.txn_id.is_some() {
        let mut guard = reg.lock().unwrap();
        if let Ok((db, accounts)) = guard.resolve(session.current_db.as_deref()) {
            let _ = run_sql("ROLLBACK", db, accounts, &mut session);
        }
        println!("[!] {} disconnected with open txn -> rolled back", peer);
    }

    println!("[-] client disconnected: {}", peer);
    Ok(())
}

/// 把值转成转义后的文本
fn escape_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

pub const NULL_TOKEN: &str = "\\N";

/// 把结果集序列化成协议文本
pub fn format_result(rs: &ResultSet) -> String {
    match rs {
        ResultSet::Ok => "OK 0".to_string(),
        ResultSet::Affected(n) => format!("OK {}", n),
        ResultSet::Rows { columns, rows } => {
            let mut out = String::new();
            out.push_str(&format!("ROWS {} {}\n", columns.len(), rows.len()));

            let header: Vec<String> = columns.iter().map(|c| escape_value(c)).collect();
            out.push_str(&header.join("\t"));
            out.push('\n');

            for row in rows {
                let cells: Vec<String> = row
                    .iter()
                    .map(|v| match v {
                        None => NULL_TOKEN.to_string(),
                        Some(s) => escape_value(s),
                    })
                    .collect();
                out.push_str(&cells.join("\t"));
                out.push('\n');
            }

            out.push_str("END");
            out
        }
    }
}

/// 右侧补空格对齐列宽
fn pad_right(s: &str, width: usize) -> String {
    let n = s.chars().count();
    if n >= width {
        s.to_string()
    } else {
        format!("{}{}", s, " ".repeat(width - n))
    }
}

/// 把输出格转成显示文本
fn display_cell(cell: &Option<String>) -> String {
    cell.clone().unwrap_or_else(|| "NULL".to_string())
}

/// 把结果集排成对齐的表格
pub fn format_for_human(rs: &ResultSet) -> String {
    match rs {
        ResultSet::Ok => "OK".to_string(),
        ResultSet::Affected(n) => format!("{} row(s) affected", n),
        ResultSet::Rows { columns, rows } => {
            if rows.is_empty() {
                return format!("(0 rows)\n{}", columns.join(" | "));
            }

            let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
            for row in rows {
                for (i, cell) in row.iter().enumerate() {
                    if i < widths.len() {
                        widths[i] = widths[i].max(display_cell(cell).chars().count());
                    }
                }
            }

            let mut out = String::new();

            let header: Vec<String> = columns
                .iter()
                .enumerate()
                .map(|(i, c)| pad_right(c, widths[i]))
                .collect();
            out.push_str(&header.join(" | "));
            out.push('\n');

            let sep: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
            out.push_str(&sep.join("-+-"));
            out.push('\n');

            for row in rows {
                let cells: Vec<String> = row
                    .iter()
                    .enumerate()
                    .map(|(i, c)| pad_right(&display_cell(c), widths[i]))
                    .collect();
                out.push_str(&cells.join(" | "));
                out.push('\n');
            }

            out.push_str(&format!("({} row(s))", rows.len()));
            out
        }
    }
}

/// 跑命令行交互循环
pub fn run_repl(reg: &mut DbRegistry) {
    let mut session = Session::new();
    let stdin = io::stdin();

    println!("MiniDB REPL ready. Type SQL, or 'exit' to quit.");

    loop {
        print!("minidb> ");
        let _ = io::stdout().flush();

        let mut line = String::new();
        match stdin.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                println!("read error: {}", e);
                break;
            }
        }

        let sql = line.trim();
        if sql.is_empty() {
            continue;
        }
        if sql.eq_ignore_ascii_case("exit") || sql.eq_ignore_ascii_case("quit") {
            break;
        }

        let outcome = match reg.resolve(session.current_db.as_deref()) {
            Ok((db, accounts)) => run_sql(sql, db, accounts, &mut session),
            Err(e) => Err(e),
        };

        let outcome = match outcome {
            Ok(rs) => {
                // SHOW DATABASES 的清单在 DbRegistry 里，这里补上
                let rs = if session.pending_show_databases {
                    session.pending_show_databases = false;
                    ResultSet::Rows {
                        columns: vec!["database".into()],
                        rows: reg
                            .list_databases()
                            .into_iter()
                            .map(|n| vec![Some(n)])
                            .collect(),
                    }
                } else {
                    rs
                };
                match session.pending_drop_db.take() {
                    Some(name) => reg.drop_db(&name).map(|_| rs),
                    None => Ok(rs),
                }
            }
            Err(e) => Err(e),
        };

        match outcome {
            Ok(rs) => println!("{}", format_for_human(&rs)),
            Err(e) => println!("ERROR: {}", e),
        }
    }

    if session.txn_id.is_some() {
        println!("warning: 退出时有未提交的事务，重启恢复时会自动回滚");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_ok() {
        assert_eq!(format_result(&ResultSet::Ok), "OK 0");
        assert_eq!(format_result(&ResultSet::Affected(3)), "OK 3");
    }

    #[test]
    fn test_format_rows() {
        let rs = ResultSet::Rows {
            columns: vec!["id".into(), "name".into()],
            rows: vec![
                vec![Some("1".into()), Some("Alice".into())],
                vec![Some("2".into()), Some("Bob".into())],
            ],
        };
        assert_eq!(format_result(&rs), "ROWS 2 2\nid\tname\n1\tAlice\n2\tBob\nEND");
    }

    #[test]
    fn test_format_rows_null_cell() {
        let rs = ResultSet::Rows {
            columns: vec!["id".into(), "name".into()],
            rows: vec![
                vec![Some("1".into()), None],
                vec![Some("2".into()), Some("NULL".into())],
                vec![Some("3".into()), Some("\\N".into())],
            ],
        };
        let out = format_result(&rs);
        assert_eq!(out, "ROWS 2 3\nid\tname\n1\t\\N\n2\tNULL\n3\t\\\\N\nEND");
    }

    #[test]
    fn test_escape_value() {
        assert_eq!(escape_value("a\tb"), "a\\tb");
        assert_eq!(escape_value("line1\nline2"), "line1\\nline2");
        assert_eq!(escape_value("C:\\temp"), "C:\\\\temp");
    }

    #[test]
    fn test_format_for_human_has_header_and_count() {
        let rs = ResultSet::Rows {
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec![Some("1".into()), None]],
        };
        let out = format_for_human(&rs);
        assert!(out.contains("id"));
        assert!(out.contains("NULL"), "got: {}", out);
        assert!(out.contains("(1 row(s))"));
    }

}
