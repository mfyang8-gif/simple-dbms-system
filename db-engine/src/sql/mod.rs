pub mod token;
pub mod lexer;
pub mod ast;
pub(crate) mod parser;
pub mod executor;

use crate::database::Database;
pub use executor::{ResultSet, Session};

/// 执行一条 SQL 文本
pub fn run_sql(
    sql: &str,
    db: &mut Database,
    accounts: Option<&mut Database>,
    session: &mut Session,
) -> Result<ResultSet, String> {
    let tokens = lexer::Lexer::new(sql).tokenize()?;
    let stmt = parser::Parser::new(tokens).parse()?;
    executor::execute(stmt, db, accounts, session)
}
