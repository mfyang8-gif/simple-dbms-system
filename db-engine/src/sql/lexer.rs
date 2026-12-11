use crate::sql::token::Token;

pub struct Lexer {
    input: Vec<char>,
    pos: usize,
}

impl Lexer {
    /// 按字符建词法器
    pub fn new(input: &str) -> Self {
        Self { input: input.chars().collect(), pos: 0 }
    }

    /// 切成记号序列
    pub fn tokenize(mut self) -> Result<Vec<Token>, String> {
        let mut tokens = Vec::new();
        loop {
            self.skip_whitespace();
            if self.pos >= self.input.len() {
                tokens.push(Token::Eof);
                return Ok(tokens);
            }
            let tok = self.next_token()?;
            tokens.push(tok);
        }
    }

    /// 跳过空白字符
    fn skip_whitespace(&mut self) {
        while self.pos < self.input.len() && self.input[self.pos].is_whitespace() {
            self.pos += 1;
        }
    }

    /// 看当前字符不移动
    fn peek(&self) -> Option<char> {
        self.input.get(self.pos).copied()
    }

    /// 取当前字符并前移
    fn advance(&mut self) -> char {
        let c = self.input[self.pos];
        self.pos += 1;
        c
    }

    /// 切出下一个记号
    fn next_token(&mut self) -> Result<Token, String> {
        let c = self.peek().unwrap();
        match c {
            '(' => { self.advance(); Ok(Token::LParen) }
            ')' => { self.advance(); Ok(Token::RParen) }
            ',' => { self.advance(); Ok(Token::Comma) }
            ';' => { self.advance(); Ok(Token::Semicolon) }
            '*' => { self.advance(); Ok(Token::Star) }
            '.' => { self.advance(); Ok(Token::Dot) }

            '=' => { self.advance(); Ok(Token::Eq) }
            '!' => {
                self.advance();
                if self.peek() == Some('=') { self.advance(); Ok(Token::Neq) }
                else { Err("expected '=' after '!'".to_string()) }
            }
            '<' => {
                self.advance();
                if self.peek() == Some('=') { self.advance(); Ok(Token::Le) }
                else { Ok(Token::Lt) }
            }
            '>' => {
                self.advance();
                if self.peek() == Some('=') { self.advance(); Ok(Token::Ge) }
                else { Ok(Token::Gt) }
            }

            c if c.is_alphabetic() || c == '_' => {
                let mut s = String::new();
                while let Some(ch) = self.peek() {
                    if ch.is_alphanumeric() || ch == '_' {
                        s.push(ch);
                        self.advance();
                    } else {
                        break;
                    }
                }
                match s.to_uppercase().as_str() {
                    "SELECT" => Ok(Token::Select),
                    "FROM" => Ok(Token::From),
                    "WHERE" => Ok(Token::Where),
                    "INSERT" => Ok(Token::Insert),
                    "INTO" => Ok(Token::Into),
                    "VALUES" => Ok(Token::Values),
                    "UPDATE" => Ok(Token::Update),
                    "SET" => Ok(Token::Set),
                    "DELETE" => Ok(Token::Delete),
                    "CREATE" => Ok(Token::Create),
                    "TABLE" => Ok(Token::Table),
                    "DROP" => Ok(Token::Drop),
                    "AND" => Ok(Token::And),
                    "OR" => Ok(Token::Or),
                    "NOT" => Ok(Token::Not),
                    "LIKE" => Ok(Token::Like),
                    "IS" => Ok(Token::Is),
                    "JOIN" => Ok(Token::Join),
                    "ON" => Ok(Token::On),
                    "GROUP" => Ok(Token::Group),
                    "BY" => Ok(Token::By),
                    "ORDER" => Ok(Token::Order),
                    "ASC" => Ok(Token::Asc),
                    "DESC" => Ok(Token::Desc),
                    "HAVING" => Ok(Token::Having),
                    "LIMIT" => Ok(Token::Limit),
                    "BEGIN" => Ok(Token::Begin),
                    "COMMIT" => Ok(Token::Commit),
                    "ROLLBACK" => Ok(Token::Rollback),
                    "INT" => Ok(Token::Int),
                    "VARCHAR" => Ok(Token::Varchar),
                    "PRIMARY" => Ok(Token::Primary),
                    "KEY" => Ok(Token::Key),
                    "NULL" => Ok(Token::Null),
                    "UNIQUE" => Ok(Token::Unique),
                    "DEFAULT" => Ok(Token::Default),
                    "CHECK" => Ok(Token::Check),
                    "AS" => Ok(Token::As),
                    "DISTINCT" => Ok(Token::Distinct),
                    "SUM" => Ok(Token::Sum),
                    "COUNT" => Ok(Token::Count),
                    "AVG" => Ok(Token::Avg),
                    "MIN" => Ok(Token::Min),
                    "MAX" => Ok(Token::Max),
                    "USER" => Ok(Token::User),
                    "PASSWORD" => Ok(Token::Password),
                    "LOGIN" => Ok(Token::Login),
                    "GRANT" => Ok(Token::Grant),
                    "REVOKE" => Ok(Token::Revoke),
                    "TO" => Ok(Token::To),
                    "ALL" => Ok(Token::All),
                    "DATABASE" => Ok(Token::Database),
                    "USE" => Ok(Token::Use),
                    "VIEW" => Ok(Token::View),
                    "SHOW" => Ok(Token::Show),
                    "TABLES" => Ok(Token::Tables),
                    "DATABASES" => Ok(Token::Databases),
                    "DESCRIBE" => Ok(Token::Describe),
                    "TRUNCATE" => Ok(Token::Truncate),
                    "ALTER" => Ok(Token::Alter),
                    "RENAME" => Ok(Token::Rename),
                    "COLUMN" => Ok(Token::Column),
                    _ => Ok(Token::Ident(s)),
                }

            }

            c if c.is_ascii_digit() => {
                let mut s = String::new();
                while let Some(ch) = self.peek() {
                    if ch.is_ascii_digit() {
                        s.push(ch);
                        self.advance();
                    } else {
                        break;
                    }
                }
                s.parse::<i64>().map(Token::Number).map_err(|e| e.to_string())
            }
            '\'' | '"' => {
                let quote = self.advance();
                let mut s = String::new();
                loop {
                    match self.peek() {
                        None => return Err("unterminated string literal".to_string()),
                        Some(ch) if ch == quote => {
                            self.advance();
                            if self.peek() == Some(quote) {
                                s.push(quote);
                                self.advance();
                            } else {
                                break;
                            }
                        }
                        Some(ch) => {
                            s.push(ch);
                            self.advance();
                        }
                    }
                }
                Ok(Token::Str(s))
            }

            _ => Err(format!("unexpected character: '{}'", c)),
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试辅助，切成记号
    fn tokens(sql: &str) -> Vec<Token> {
        Lexer::new(sql).tokenize().unwrap()
    }

    /// 测试最简单的查询
    #[test]
    fn test_simple_select() {
        assert_eq!(
            tokens("SELECT * FROM users"),
            vec![Token::Select, Token::Star, Token::From, Token::Ident("users".into()), Token::Eof]
        );
    }

    /// 测试比较条件
    #[test]
    fn test_where_condition() {
        assert_eq!(
            tokens("age > 18"),
            vec![Token::Ident("age".into()), Token::Gt, Token::Number(18), Token::Eof]
        );
    }

    /// 测试关键字不分大小写
    #[test]
    fn test_keywords_case_insensitive() {
        assert_eq!(
            tokens("select from where"),
            vec![Token::Select, Token::From, Token::Where, Token::Eof]
        );
    }

    /// 测试单引号字符串
    #[test]
    fn test_string_literal_single_quote() {
        assert_eq!(
            tokens("'hello'"),
            vec![Token::Str("hello".into()), Token::Eof]
        );
    }

    /// 测试双写引号转义
    #[test]
    fn test_string_literal_escaped_quote() {
        assert_eq!(
            tokens("'it''s ok'"),
            vec![Token::Str("it's ok".into()), Token::Eof]
        );
    }

    /// 测试插入语句
    #[test]
    fn test_insert_values() {
        assert_eq!(
            tokens("INSERT INTO users VALUES (1, 'Alice')"),
            vec![
                Token::Insert, Token::Into, Token::Ident("users".into()),
                Token::Values, Token::LParen, Token::Number(1), Token::Comma,
                Token::Str("Alice".into()), Token::RParen, Token::Eof
            ]
        );
    }

    /// 测试 AND 与 LIKE
    #[test]
    fn test_multi_condition_and_or() {
        assert_eq!(
            tokens("id = 1 AND name LIKE '%张%'"),
            vec![
                Token::Ident("id".into()), Token::Eq, Token::Number(1),
                Token::And,
                Token::Ident("name".into()), Token::Like, Token::Str("%张%".into()),
                Token::Eof
            ]
        );
    }

    /// 测试 SHOW TABLES
    #[test]
    fn test_show_keyword() {
        assert_eq!(
            tokens("SHOW TABLES"),
            vec![Token::Show, Token::Tables, Token::Eof]
        );
        assert_eq!(
            tokens("show tables"),
            vec![Token::Show, Token::Tables, Token::Eof]
        );
        assert_eq!(
            tokens("SHOW DATABASES"),
            vec![Token::Show, Token::Databases, Token::Eof]
        );
        assert_eq!(
            tokens("show databases"),
            vec![Token::Show, Token::Databases, Token::Eof]
        );
    }

    /// 测试 DESCRIBE 不被截断
    #[test]
    fn test_describe_keyword() {
        assert_eq!(
            tokens("DESCRIBE t"),
            vec![Token::Describe, Token::Ident("t".into()), Token::Eof]
        );
        assert_eq!(tokens("DESC"), vec![Token::Desc, Token::Eof]);
    }

    /// 测试 TRUNCATE
    #[test]
    fn test_truncate_keyword() {
        assert_eq!(
            tokens("TRUNCATE TABLE t"),
            vec![Token::Truncate, Token::Table, Token::Ident("t".into()), Token::Eof]
        );
    }

    /// 测试 ALTER
    #[test]
    fn test_alter_keyword() {
        assert_eq!(
            tokens("ALTER TABLE t RENAME COLUMN a TO b"),
            vec![
                Token::Alter, Token::Table, Token::Ident("t".into()),
                Token::Rename, Token::Column, Token::Ident("a".into()),
                Token::To, Token::Ident("b".into()), Token::Eof
            ]
        );
    }

    /// 测试 IS NULL
    #[test]
    fn test_is_null_keywords() {
        assert_eq!(
            tokens("name IS NULL"),
            vec![Token::Ident("name".into()), Token::Is, Token::Null, Token::Eof]
        );
        assert_eq!(
            tokens("name IS NOT NULL"),
            vec![
                Token::Ident("name".into()), Token::Is, Token::Not, Token::Null, Token::Eof
            ]
        );
    }

    /// 测试三个比较符
    #[test]
    fn test_comparison_operators() {
        assert_eq!(
            tokens("a >= 1 AND b != 2 AND c <= 3"),
            vec![
                Token::Ident("a".into()), Token::Ge, Token::Number(1),
                Token::And,
                Token::Ident("b".into()), Token::Neq, Token::Number(2),
                Token::And,
                Token::Ident("c".into()), Token::Le, Token::Number(3),
                Token::Eof
            ]
        );
    }
    /// 测试聚合函数名
    #[test]
    fn test_agg_function_keywords() {
        assert_eq!(
            tokens("count(*) group by"),
            vec![
                Token::Count, Token::LParen, Token::Star, Token::RParen,
                Token::Group, Token::By, Token::Eof
            ]
        );
    }
    /// 测试 HAVING
    #[test]
    fn test_having_is_keyword() {
        assert_eq!(tokens("HAVING"), vec![Token::Having, Token::Eof]);
    }
    /// 测试建视图
    #[test]
    fn test_view_keyword() {
        assert_eq!(
            tokens("CREATE VIEW v AS SELECT * FROM t"),
            vec![
                Token::Create, Token::View, Token::Ident("v".into()), Token::As,
                Token::Select, Token::Star, Token::From, Token::Ident("t".into()),
                Token::Eof
            ]
        );
    }

}
