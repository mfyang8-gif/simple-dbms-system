use crate::sql::ast::*;
use crate::sql::token::Token;

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    /// 构造解析器并初始化读取位置
    pub fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    /// 解析一条完整语句并校验结尾
    pub fn parse(&mut self) -> Result<Statement, String> {
        let stmt = self.parse_statement()?;
        if self.peek() == &Token::Semicolon { self.advance(); }
        if self.peek() != &Token::Eof {
            return Err(format!("expected end of statement, got {:?}", self.peek()));
        }
        Ok(stmt)
    }

    /// 按首关键字分发到对应语句解析
    fn parse_statement(&mut self) -> Result<Statement, String> {
        match self.peek().clone() {
            Token::Select  => self.parse_select(),
            Token::Insert  => self.parse_insert(),
            Token::Update  => self.parse_update(),
            Token::Delete  => self.parse_delete(),
            Token::Create  => self.parse_create(),
            Token::Drop    => self.parse_drop(),
            Token::Begin   => { self.advance(); Ok(Statement::Begin) }
            Token::Commit  => { self.advance(); Ok(Statement::Commit) }
            Token::Grant   => self.parse_grant(),
            Token::Revoke  => self.parse_revoke(),
            Token::Login   => self.parse_login(),
            Token::Use     => self.parse_use(),
            Token::Show    => self.parse_show(),
            Token::Describe => self.parse_describe(),
            Token::Truncate => self.parse_truncate(),
            Token::Alter   => self.parse_alter_table(),
            Token::Rollback => { self.advance(); Ok(Statement::Rollback) }
            tok => Err(format!("expected statement keyword, got {:?}", tok)),
        }
    }

    /// 查看当前 token 但不前移
    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    /// 取走当前 token 并前移一位
    fn advance(&mut self) -> Token {
        let tok = self.tokens.get(self.pos).cloned().unwrap_or(Token::Eof);
        self.pos += 1;
        tok
    }

    /// 断言当前 token 为指定值并前移
    fn expect(&mut self, expected: &Token) -> Result<(), String> {
        if self.peek() == expected {
            self.advance();
            Ok(())
        } else {
            Err(format!("expected {:?}, got {:?}", expected, self.peek()))
        }
    }

    /// 取一个标识符，否则报错
    fn expect_ident(&mut self) -> Result<String, String> {
        match self.advance() {
            Token::Ident(s) => Ok(s),
            tok => Err(format!("expected identifier, got {:?}", tok)),
        }
    }

    /// 解析 GRANT 授权语句
    fn parse_grant(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Grant)?;
        let privs = self.parse_priv_list()?;
        self.expect(&Token::On)?;
        let table = self.expect_ident()?;
        self.expect(&Token::To)?;
        let user = self.expect_ident()?;
        Ok(Statement::Grant { privs, table, user })
    }

    /// 解析 REVOKE 收权语句
    fn parse_revoke(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Revoke)?;
        let privs = self.parse_priv_list()?;
        self.expect(&Token::On)?;
        let table = self.expect_ident()?;
        self.expect(&Token::From)?;
        let user = self.expect_ident()?;
        Ok(Statement::Revoke { privs, table, user })
    }

    /// 解析 CREATE USER 建用户语句
    fn parse_create_user(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Create)?;
        self.expect(&Token::User)?;
        let name = self.expect_ident()?;
        self.expect(&Token::Password)?;
        let password = self.expect_password()?;
        Ok(Statement::CreateUser { name, password })
    }
    /// 取 IDENTIFIED BY 后的密码
    fn expect_password(&mut self) -> Result<String, String> {
        match self.advance() {
            Token::Str(s) => Ok(s),
            tok => Err(format!("expected password string literal, got {:?}", tok)),
        }
    }

    /// 解析 SELECT 的各子句
    fn parse_select(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Select)?;
        let distinct = if self.peek() == &Token::Distinct {
            self.advance();
            true
        } else {
            false
        };

        let columns = self.parse_select_items()?;
        self.expect(&Token::From)?;
        let table = self.expect_ident()?;
        let joins = self.parse_joins()?;
        let filter = self.parse_where()?;
        let group_by = self.parse_group_by()?;
        let having = self.parse_having()?;
        let order_by = self.parse_order_by()?;
        let limit = self.parse_limit()?;
        Ok(Statement::Select {
            distinct, columns, table, filter, joins, group_by, having, order_by, limit,
        })
    }

    /// 解析 JOIN 子句列表
    fn parse_joins(&mut self) -> Result<Vec<JoinClause>, String> {
        let mut joins = Vec::new();
        while self.peek() == &Token::Join {
            self.advance();
            let table = self.expect_ident()?;
            self.expect(&Token::On)?;

            let lt = self.expect_ident()?;
            self.expect(&Token::Dot)?;
            let lc = self.expect_ident()?;

            self.expect(&Token::Eq)?;

            let rt = self.expect_ident()?;
            self.expect(&Token::Dot)?;
            let rc = self.expect_ident()?;

            joins.push(JoinClause {
                table,
                left_col: format!("{}.{}", lt, lc),
                right_col: format!("{}.{}", rt, rc),
            });
        }
        Ok(joins)
    }
    /// 解析 GROUP BY 分组列
    fn parse_group_by(&mut self) -> Result<Vec<String>, String> {
        let mut cols = Vec::new();
        if self.peek() != &Token::Group {
            return Ok(cols);
        }
        self.advance();
        self.expect(&Token::By)?;

        loop {
            let mut col = self.expect_ident()?;
            if self.peek() == &Token::Dot {
                self.advance();
                col = format!("{}.{}", col, self.expect_ident()?);
            }
            cols.push(col);

            if self.peek() != &Token::Comma { break; }
            self.advance();
        }
        Ok(cols)
    }
    /// 解析 ORDER BY 排序项
    fn parse_order_by(&mut self) -> Result<Vec<OrderByItem>, String> {
        let mut items = Vec::new();
        if self.peek() != &Token::Order {
            return Ok(items);
        }
        self.advance();
        self.expect(&Token::By)?;

        loop {
            let expr = self.parse_primary()?;
            let asc = match self.peek() {
                Token::Asc  => { self.advance(); true }
                Token::Desc => { self.advance(); false }
                _ => true,
            };
            items.push(OrderByItem { expr, asc });

            if self.peek() != &Token::Comma { break; }
            self.advance();
        }
        Ok(items)
    }

    /// 解析 HAVING 过滤表达式
    fn parse_having(&mut self) -> Result<Option<Expr>, String> {
        if self.peek() == &Token::Having {
            self.advance();
            Ok(Some(self.parse_expr_or()?))
        } else {
            Ok(None)
        }
    }

    /// 解析 LIMIT 行数上限
    fn parse_limit(&mut self) -> Result<Option<usize>, String> {
        if self.peek() != &Token::Limit {
            return Ok(None);
        }
        self.advance();
        match self.advance() {
            Token::Number(n) if n >= 0 => Ok(Some(n as usize)),
            tok => Err(format!("expected non-negative integer after LIMIT, got {:?}", tok)),
        }
    }
    /// 解析 UPDATE 赋值与条件
    fn parse_update(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Update)?;
        let table = self.expect_ident()?;
        self.expect(&Token::Set)?;

        let mut assignments = Vec::new();
        loop {
            let column = self.expect_ident()?;
            self.expect(&Token::Eq)?;
            let value = self.parse_primary()?;
            assignments.push((column, value));

            if self.peek() != &Token::Comma { break; }
            self.advance();
        }

        let filter = self.parse_where()?;
        Ok(Statement::Update { table, assignments, filter })
    }

    /// 解析 INSERT 表名与多行值
    fn parse_insert(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Insert)?;
        self.expect(&Token::Into)?;
        let table = self.expect_ident()?;

        let mut columns = Vec::new();
        if self.peek() == &Token::LParen {
            self.advance();
            loop {
                columns.push(self.expect_ident()?);
                if self.peek() != &Token::Comma { break; }
                self.advance();
            }
            self.expect(&Token::RParen)?;
        }

        self.expect(&Token::Values)?;

        let mut rows = Vec::new();
        loop {
            self.expect(&Token::LParen)?;
            let mut values = Vec::new();
            loop {
                values.push(self.parse_primary()?);
                if self.peek() != &Token::Comma { break; }
                self.advance();
            }
            self.expect(&Token::RParen)?;
            rows.push(values);

            if self.peek() != &Token::Comma { break; }
            self.advance();
        }

        Ok(Statement::Insert { table, columns, rows })
    }

    /// 解析 DELETE 表名与条件
    fn parse_delete(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Delete)?;
        self.expect(&Token::From)?;
        let table = self.expect_ident()?;
        let filter = self.parse_where()?;
        Ok(Statement::Delete { table, filter })
    }
    /// 按对象类型分发 CREATE 语句
    fn parse_create(&mut self) -> Result<Statement, String> {
        if self.peek_at(1) == &Token::User { return self.parse_create_user(); }
        if self.peek_at(1) == &Token::Database { return self.parse_create_database(); }
        if self.peek_at(1) == &Token::View { return self.parse_create_view(); }
        self.parse_create_table()
    }
    /// 查看偏移位置的 token
    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens.get(self.pos + offset).unwrap_or(&Token::Eof)
    }
    /// 解析 CREATE DATABASE 语句
    fn parse_create_database(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Create)?;
        self.expect(&Token::Database)?;
        let name = self.expect_ident()?;
        Ok(Statement::CreateDatabase { name })
    }
    /// 解析 CREATE VIEW 名称与查询
    fn parse_create_view(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Create)?;
        self.expect(&Token::View)?;
        let name = self.expect_ident()?;
        self.expect(&Token::As)?;
        let query = self.parse_select()?;
        Ok(Statement::CreateView { name, query: Box::new(query) })
    }
    /// 解析 USE 切换数据库语句
    fn parse_use(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Use)?;
        let name = self.expect_ident()?;
        Ok(Statement::Use { name })
    }

    /// 解析 SHOW 展示指令
    fn parse_show(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Show)?;
        match self.peek() {
            Token::Tables => {
                self.advance();
                Ok(Statement::ShowTables)
            }
            Token::Databases => {
                self.advance();
                Ok(Statement::ShowDatabases)
            }
            other => Err(format!("expected TABLES or DATABASES, got {:?}", other)),
        }
    }

    /// 解析 DESCRIBE 表结构语句
    fn parse_describe(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Describe)?;
        let name = self.expect_ident()?;
        Ok(Statement::DescribeTable { name })
    }

    /// 解析 TRUNCATE 清空表语句
    fn parse_truncate(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Truncate)?;
        self.expect(&Token::Table)?;
        let name = self.expect_ident()?;
        Ok(Statement::TruncateTable { name })
    }

    /// 解析数字、字符串、布尔与 NULL
    fn parse_literal(&mut self) -> Result<LitValue, String> {
        match self.advance() {
            Token::Number(n) => Ok(LitValue::Number(n)),
            Token::Str(s) => Ok(LitValue::Str(s)),
            Token::Null => Ok(LitValue::Null),
            tok => Err(format!("expected literal, got {:?}", tok)),
        }
    }

    /// 解析 ALTER TABLE 增删列操作
    fn parse_alter_table(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Alter)?;
        self.expect(&Token::Table)?;
        let table = self.expect_ident()?;

        let action = match (self.peek().clone(), self.peek_at(1).clone()) {
            (Token::Rename, Token::Column) => {
                self.advance();
                self.expect(&Token::Column)?;
                let from = self.expect_ident()?;
                self.expect(&Token::To)?;
                let to = self.expect_ident()?;
                AlterAction::RenameColumn { from, to }
            }
            (Token::Set, Token::Default) => {
                self.advance();
                self.expect(&Token::Default)?;
                let column = self.expect_ident()?;
                self.expect(&Token::Eq)?;
                let value = self.parse_literal()?;
                AlterAction::SetDefault { column, value }
            }
            (Token::Drop, Token::Default) => {
                self.advance();
                self.expect(&Token::Default)?;
                let column = self.expect_ident()?;
                AlterAction::DropDefault { column }
            }
            (tok, _) => {
                return Err(format!(
                    "ALTER TABLE form not supported yet (got {:?} after table name)", tok
                ))
            }
        };
        Ok(Statement::AlterTable { table, action })
    }
    /// 解析列定义、主键、唯一与外键
    fn parse_create_table(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Create)?;
        self.expect(&Token::Table)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LParen)?;

        let mut columns = Vec::new();
        let mut checks: Vec<Expr> = Vec::new();
        loop {
            if self.peek() == &Token::Check {
                checks.push(self.parse_check_clause()?);
            } else {
                let col_name = self.expect_ident()?;
                let data_type = match self.advance() {
                    Token::Int => DataType::Int,
                    Token::Varchar => {
                        self.expect(&Token::LParen)?;
                        let size = match self.advance() {
                            Token::Number(n) => n as usize,
                            tok => return Err(format!("expected varchar size, got {:?}", tok)),
                        };
                        self.expect(&Token::RParen)?;
                        DataType::Varchar(size)
                    }
                    tok => return Err(format!("expected type, got {:?}", tok)),
                };
                let mut primary_key = false;
                let mut not_null = false;
                let mut unique = false;
                let mut default: Option<LitValue> = None;
                loop {
                    if self.peek() == &Token::Primary {
                        self.advance();
                        self.expect(&Token::Key)?;
                        primary_key = true;
                    } else if self.peek() == &Token::Not {
                        self.advance();
                        self.expect(&Token::Null)?;
                        not_null = true;
                    } else if self.peek() == &Token::Unique {
                        self.advance();
                        unique = true;
                    } else if self.peek() == &Token::Default {
                        self.advance();
                        default = match self.advance() {
                            Token::Number(n) => Some(LitValue::Number(n)),
                            Token::Str(s) => Some(LitValue::Str(s)),
                            Token::Null => None,
                            tok => return Err(format!("expected literal after DEFAULT, got {:?}", tok)),
                        };
                    } else if self.peek() == &Token::Check {
                        checks.push(self.parse_check_clause()?);
                    } else {
                        break;
                    }
                }
                columns.push(ColumnDef { name: col_name, data_type, primary_key, not_null, unique, default });
            }

            if self.peek() != &Token::Comma { break; }
            self.advance();
        }

        self.expect(&Token::RParen)?;
        Ok(Statement::CreateTable { name, columns, checks })
    }

    /// 解析 CHECK 约束表达式
    fn parse_check_clause(&mut self) -> Result<Expr, String> {
        self.expect(&Token::Check)?;
        self.expect(&Token::LParen)?;
        let cond = self.parse_expr_or()?;
        self.expect(&Token::RParen)?;
        if expr_contains_aggregate(&cond) {
            return Err("aggregate functions are not allowed in CHECK".to_string());
        }
        Ok(cond)
    }

    /// 解析 DROP 各类对象语句
    fn parse_drop(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Drop)?;

        if self.peek() == &Token::View {
            self.advance();
            let name = self.expect_ident()?;
            return Ok(Statement::DropView { name });
        }
        if self.peek() == &Token::User {
            self.advance();
            let name = self.expect_ident()?;
            return Ok(Statement::DropUser { name });
        }
        if self.peek() == &Token::Database {
            self.advance();
            let name = self.expect_ident()?;
            return Ok(Statement::DropDatabase { name });
        }

        self.expect(&Token::Table)?;
        let name = self.expect_ident()?;
        Ok(Statement::DropTable { name })
    }
    /// 解析单个权限名
    fn parse_one_priv(&mut self) -> Result<Priv, String> {
        match self.advance() {
            Token::Select => Ok(Priv::Select),
            Token::Insert => Ok(Priv::Insert),
            Token::Update => Ok(Priv::Update),
            Token::Delete => Ok(Priv::Delete),
            tok => Err(format!(
                "expected privilege (SELECT/INSERT/UPDATE/DELETE), got {:?}", tok)),
        }
    }

    /// 解析逗号分隔的权限列表
    fn parse_priv_list(&mut self) -> Result<Vec<Priv>, String> {
        if self.peek() == &Token::All {
            self.advance();
            return Ok(vec![Priv::Select, Priv::Insert, Priv::Update, Priv::Delete]);
        }

        let mut out = Vec::new();
        loop {
            out.push(self.parse_one_priv()?);
            if self.peek() != &Token::Comma { break; }
            self.advance();
        }
        Ok(out)
    }
    /// 解析选择列表与聚合项
    fn parse_select_items(&mut self) -> Result<Vec<SelectItem>, String> {
        if self.peek() == &Token::Star {
            self.advance();
            return Ok(vec![SelectItem::Star]);
        }

        let mut columns = vec![];
        loop {
            let func = match self.peek() {
                Token::Sum   => Some(AggFunc::Sum),
                Token::Count => Some(AggFunc::Count),
                Token::Avg   => Some(AggFunc::Avg),
                Token::Min   => Some(AggFunc::Min),
                Token::Max   => Some(AggFunc::Max),
                _ => None,
            };

            if let Some(func) = func {
                self.advance();
                self.expect(&Token::LParen)?;

                let column = if self.peek() == &Token::Star {
                    if func != AggFunc::Count {
                        return Err(format!("{:?}(*) is not allowed, only COUNT(*)", func));
                    }
                    self.advance();
                    "*".to_string()
                } else {
                    let mut name = self.expect_ident()?;
                    if self.peek() == &Token::Dot {
                        self.advance();
                        name = format!("{}.{}", name, self.expect_ident()?);
                    }
                    name
                };

                self.expect(&Token::RParen)?;
                columns.push(SelectItem::Aggregate { func, column });
            } else {
                let first = self.expect_ident()?;
                if self.peek() == &Token::Dot {
                    self.advance();
                    let col = self.expect_ident()?;
                    columns.push(SelectItem::TableColumn { table: first, col });
                } else {
                    columns.push(SelectItem::Column(first));
                }
            }

            if self.peek() != &Token::Comma { break; }
            self.advance();
        }
        Ok(columns)
    }

    /// 解析 WHERE 过滤表达式
    fn parse_where(&mut self) -> Result<Option<Expr>, String> {
        if self.peek() == &Token::Where {
            self.advance();
            Ok(Some(self.parse_expr_or()?))
        } else {
            Ok(None)
        }
    }

    /// 解析 OR 连接的表达式
    fn parse_expr_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_expr_and()?;
        while self.peek() == &Token::Or {
            self.advance();
            let right = self.parse_expr_and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    /// 解析 AND 连接的表达式
    fn parse_expr_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_expr_not()?;
        while self.peek() == &Token::And {
            self.advance();
            let right = self.parse_expr_not()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    /// 解析 NOT 一元取反
    fn parse_expr_not(&mut self) -> Result<Expr, String> {
        if self.peek() == &Token::Not {
            self.advance();
            let inner = self.parse_expr_not()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.parse_comparison()
    }

    /// 解析比较与 LIKE、IS NULL 谓词
    fn parse_comparison(&mut self) -> Result<Expr, String> {
        let left = self.parse_primary()?;
        let tok = self.peek().clone();
        match tok {
            Token::Eq | Token::Neq | Token::Lt | Token::Le | Token::Gt | Token::Ge => {
                self.advance();
                let op = match tok {
                    Token::Eq => BinOp::Eq,
                    Token::Neq => BinOp::Neq,
                    Token::Lt => BinOp::Lt,
                    Token::Le => BinOp::Le,
                    Token::Gt => BinOp::Gt,
                    Token::Ge => BinOp::Ge,
                    _ => unreachable!(),
                };
                let right = self.parse_primary()?;
                Ok(Expr::BinOp { left: Box::new(left), op, right: Box::new(right) })
            }
            Token::Like => {
                self.advance();
                if let Token::Str(pattern) = self.advance() {
                    Ok(Expr::Like { expr: Box::new(left), pattern })
                } else {
                    Err("expected string pattern after LIKE".to_string())
                }
            }
            Token::Is => {
                self.advance();
                let negated = if self.peek() == &Token::Not {
                    self.advance();
                    true
                } else {
                    false
                };
                self.expect(&Token::Null)?;
                Ok(Expr::IsNull { expr: Box::new(left), negated })
            }
            _ => Ok(left),
        }
    }

    /// 解析括号、列名、字面量与函数
    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.advance() {
            Token::Ident(name) => {
                if self.peek() == &Token::Dot {
                    self.advance();
                    let col = self.expect_ident()?;
                    Ok(Expr::QualifiedColumn { table: name, col })
                } else {
                    Ok(Expr::Column(name))
                }
            }
            Token::Sum   => self.parse_agg_call(AggFunc::Sum),
            Token::Count => self.parse_agg_call(AggFunc::Count),
            Token::Avg   => self.parse_agg_call(AggFunc::Avg),
            Token::Min   => self.parse_agg_call(AggFunc::Min),
            Token::Max   => self.parse_agg_call(AggFunc::Max),
            Token::Number(n) => Ok(Expr::Literal(LitValue::Number(n))),
            Token::Str(s) => Ok(Expr::Literal(LitValue::Str(s))),
            Token::Null => Ok(Expr::Literal(LitValue::Null)),
            Token::LParen => {
                let inner = self.parse_expr_or()?;
                self.expect(&Token::RParen)?;
                Ok(inner)
            }
            tok => Err(format!("unexpected token in expression: {:?}", tok)),
        }
    }

    /// 解析聚合函数及其参数
    fn parse_agg_call(&mut self, func: AggFunc) -> Result<Expr, String> {
        self.expect(&Token::LParen)?;
        let column = if self.peek() == &Token::Star {
            if func != AggFunc::Count {
                return Err(format!("{:?}(*) is not allowed, only COUNT(*)", func));
            }
            self.advance();
            "*".to_string()
        } else {
            let mut name = self.expect_ident()?;
            if self.peek() == &Token::Dot {
                self.advance();
                name = format!("{}.{}", name, self.expect_ident()?);
            }
            name
        };
        self.expect(&Token::RParen)?;
        Ok(Expr::Aggregate { func, column })
    }
    /// 解析 LOGIN 登录语句
    fn parse_login(&mut self) -> Result<Statement, String> {
        self.expect(&Token::Login)?;
        let name = self.expect_ident()?;
        self.expect(&Token::Password)?;
        let password = self.expect_password()?;
        Ok(Statement::Login { name, password })
    }
}
/// 把表达式文本解析成语法树
pub fn parse_expression(sql: &str) -> Result<Expr, String> {
    let tokens = crate::sql::lexer::Lexer::new(sql).tokenize()?;
    let mut p = Parser::new(tokens);
    let e = p.parse_expr_or()?;
    if p.peek() != &Token::Eof {
        return Err(format!("unexpected token after expression: {:?}", p.peek()));
    }
    Ok(e)
}

/// 把 SELECT 语句还原成 SQL 文本
pub fn select_to_sql(s: &Statement) -> Result<String, String> {
    let Statement::Select {
        distinct, columns, table, joins, filter, group_by, having, order_by, limit,
    } = s else {
        return Err("view definition must be a SELECT".to_string());
    };

    let mut out = String::from("SELECT ");
    if *distinct {
        out.push_str("DISTINCT ");
    }
    let items: Vec<String> = columns.iter().map(select_item_to_sql).collect();
    out.push_str(&items.join(", "));
    out.push_str(" FROM ");
    out.push_str(table);

    for j in joins {
        out.push_str(&format!(" JOIN {} ON {} = {}", j.table, j.left_col, j.right_col));
    }
    if let Some(f) = filter {
        out.push_str(" WHERE ");
        out.push_str(&expr_to_sql(f, 0)?);
    }
    if !group_by.is_empty() {
        out.push_str(" GROUP BY ");
        out.push_str(&group_by.join(", "));
    }
    if let Some(h) = having {
        out.push_str(" HAVING ");
        out.push_str(&expr_to_sql(h, 0)?);
    }
    if !order_by.is_empty() {
        let mut parts = Vec::with_capacity(order_by.len());
        for o in order_by {
            let e = expr_to_sql(&o.expr, 0)?;
            parts.push(if o.asc { e } else { format!("{} DESC", e) });
        }
        out.push_str(" ORDER BY ");
        out.push_str(&parts.join(", "));
    }
    if let Some(n) = limit {
        out.push_str(&format!(" LIMIT {}", n));
    }
    Ok(out)
}

/// 把单个选择项还原成文本
fn select_item_to_sql(item: &SelectItem) -> String {
    match item {
        SelectItem::Star => "*".to_string(),
        SelectItem::Column(c) => c.clone(),
        SelectItem::TableColumn { table, col } => format!("{}.{}", table, col),
        SelectItem::Aggregate { func, column } => format!("{}({})", agg_to_sql(func), column),
    }
}

/// 取聚合函数的 SQL 名称
fn agg_to_sql(f: &AggFunc) -> &'static str {
    match f {
        AggFunc::Sum => "SUM",
        AggFunc::Count => "COUNT",
        AggFunc::Avg => "AVG",
        AggFunc::Min => "MIN",
        AggFunc::Max => "MAX",
    }
}

/// 按优先级为表达式加括号还原
fn expr_to_sql(e: &Expr, depth: usize) -> Result<String, String> {
    let s = match e {
        Expr::Column(c) => c.clone(),
        Expr::QualifiedColumn { table, col } => format!("{}.{}", table, col),
        Expr::Literal(LitValue::Number(n)) => n.to_string(),
        Expr::Literal(LitValue::Str(v)) => format!("'{}'", v.replace('\'', "''")),
        Expr::Literal(LitValue::Null) => "NULL".to_string(),
        Expr::BinOp { left, op, right } => {
            let o = match op {
                BinOp::Eq => "=", BinOp::Neq => "!=",
                BinOp::Lt => "<", BinOp::Le => "<=",
                BinOp::Gt => ">", BinOp::Ge => ">=",
            };
            format!("{} {} {}", expr_to_sql(left, depth + 1)?, o, expr_to_sql(right, depth + 1)?)
        }
        Expr::And(l, r) => format!("{} AND {}", expr_to_sql(l, depth + 1)?, expr_to_sql(r, depth + 1)?),
        Expr::Or(l, r) => format!("{} OR {}", expr_to_sql(l, depth + 1)?, expr_to_sql(r, depth + 1)?),
        Expr::Like { expr, pattern } => {
            format!("{} LIKE '{}'", expr_to_sql(expr, depth + 1)?, pattern.replace('\'', "''"))
        }
        Expr::IsNull { expr, negated } => {
            let not = if *negated { "NOT " } else { "" };
            format!("{} IS {}NULL", expr_to_sql(expr, depth + 1)?, not)
        }
        Expr::Not(inner) => format!("NOT {}", expr_to_sql(inner, depth + 1)?),
        Expr::Aggregate { func, column } => format!("{}({})", agg_to_sql(func), column),
    };
    Ok(if depth > 0 { format!("({})", s) } else { s })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::Lexer;
    /// 解析后再还原并断言文本一致
    fn assert_roundtrip(sql: &str) {
        let s1 = parse_sql(sql).expect("原 SQL 解析失败");
        let text = select_to_sql(&s1).expect("序列化失败");
        let s2 = parse_sql(&text)
            .unwrap_or_else(|e| panic!("序列化结果无法重新解析: {}\n{}", text, e));
        assert_eq!(s1, s2, "序列化丢了语义，输出为: {}", text);
    }

    #[test]
    fn test_select_to_sql_roundtrip() {
        let cases = [
            "SELECT * FROM t",
            "SELECT id, name FROM t",
            "SELECT DISTINCT id FROM t",
            "SELECT * FROM t WHERE a > 1 AND b = 2",
            "SELECT * FROM t WHERE (a > 1 OR b < 2) AND c = 3",
            "SELECT * FROM t WHERE NOT (a = 1 AND b = 2)",
            "SELECT * FROM t WHERE name LIKE 'A%' OR name IS NULL",
            "SELECT * FROM t WHERE name IS NOT NULL",
            "SELECT * FROM t WHERE name = 'it''s ok'",
            "SELECT u.id, o.amount FROM u JOIN o ON u.id = o.uid",
            "SELECT dept, SUM(amount) FROM t GROUP BY dept HAVING SUM(amount) > 100",
            "SELECT * FROM t ORDER BY a DESC, b ASC LIMIT 5",
            "SELECT COUNT(*) FROM t",
        ];
        for sql in cases {
            assert_roundtrip(sql);
        }
    }

    #[test]
    fn test_create_view_parses() {
        let s = parse_sql("CREATE VIEW v AS SELECT id, name FROM t WHERE id > 1").unwrap();
        match s {
            Statement::CreateView { name, query } => {
                assert_eq!(name, "v");
                assert!(matches!(*query, Statement::Select { .. }));
            }
            other => panic!("expected CreateView, got {:?}", other),
        }
    }

    /// 测试辅助，解析单条语句
    fn parse_sql(sql: &str) -> Result<Statement, String> {
        let tokens = Lexer::new(sql).tokenize()?;
        Parser::new(tokens).parse()
    }

    #[test]
    fn test_create_table_unique_and_default() {
        let s = parse_sql(
            "CREATE TABLE t (code VARCHAR(20) UNIQUE, qty INT DEFAULT 0, name VARCHAR(10) NOT NULL DEFAULT 'x')").unwrap();
        match s {
            Statement::CreateTable { columns, .. } => {
                assert_eq!(columns.len(), 3);
                assert!(columns[0].unique);
                assert_eq!(columns[0].default, None);
                assert!(!columns[1].unique);
                assert_eq!(columns[1].default, Some(LitValue::Number(0)));
                assert!(columns[2].not_null);
                assert_eq!(columns[2].default, Some(LitValue::Str("x".into())));
            }
            other => panic!("expected CreateTable, got {:?}", other),
        }
    }

    #[test]
    fn test_select_star_from() {
        let stmt = parse_sql("SELECT * FROM users").unwrap();
        assert_eq!(stmt, Statement::Select {
            distinct: false,
            columns: vec![SelectItem::Star],
            table: "users".into(),
            filter: None,
            joins: vec![],
            group_by: vec![],
            order_by: vec![],
            limit: None,
            having: None,
        });
    }

    #[test]
    fn test_select_columns() {
        let stmt = parse_sql("SELECT name, age FROM users").unwrap();
        assert_eq!(stmt, Statement::Select {
            distinct: false,
            columns: vec![
                SelectItem::Column("name".into()),
                SelectItem::Column("age".into()),
            ],
            table: "users".into(),
            filter: None,
            joins: vec![],
            group_by: vec![],
            order_by: vec![],
            limit: None,
            having: None,
        });
    }

    #[test]
    fn test_drop_table() {
        let stmt = parse_sql("DROP TABLE inventory_logs").unwrap();
        assert_eq!(stmt, Statement::DropTable { name: "inventory_logs".into() });
    }

    #[test]
    fn test_with_semicolon() {
        let stmt = parse_sql("SELECT * FROM t;").unwrap();
        assert_eq!(stmt, Statement::Select {
            distinct: false,
            columns: vec![SelectItem::Star],
            table: "t".into(),
            filter: None,
            joins: vec![],
            group_by: vec![],
            order_by: vec![],
            limit: None,
            having: None,
        });
    }

    #[test]
    fn test_error_missing_from() {
        let err = parse_sql("SELECT * users").unwrap_err();
        assert!(err.contains("expected"), "should say 'expected From': {}", err);
    }

    #[test]
    fn test_where_simple_gt() {
        let stmt = parse_sql("SELECT * FROM users WHERE age > 18").unwrap();
        if let Statement::Select { filter: Some(f), .. } = stmt {
            assert_eq!(f, Expr::BinOp {
                left: Box::new(Expr::Column("age".into())),
                op: BinOp::Gt,
                right: Box::new(Expr::Literal(LitValue::Number(18))),
            });
        } else { panic!("expected filter"); }
    }

    #[test]
    fn test_where_and() {
        let stmt = parse_sql("SELECT * FROM t WHERE id = 1 AND name = 'x'").unwrap();
        if let Statement::Select { filter: Some(Expr::And(l, r)), .. } = stmt {
            assert_eq!(*l, Expr::BinOp {
                left: Box::new(Expr::Column("id".into())),
                op: BinOp::Eq,
                right: Box::new(Expr::Literal(LitValue::Number(1))),
            });
            assert_eq!(*r, Expr::BinOp {
                left: Box::new(Expr::Column("name".into())),
                op: BinOp::Eq,
                right: Box::new(Expr::Literal(LitValue::Str("x".into()))),
            });
        } else { panic!("expected AND"); }
    }

    #[test]
    fn test_where_or_and_precedence() {
        let stmt = parse_sql("SELECT * FROM t WHERE a = 1 OR b = 2 AND c = 3").unwrap();
        if let Statement::Select { filter: Some(Expr::Or(l, r)), .. } = stmt {
            assert!(matches!(*l, Expr::BinOp { op: BinOp::Eq, .. }));
            assert!(matches!(*r, Expr::And(..)), "right should be And, got {:?}", r);
        } else { panic!("expected Or at top"); }
    }

    #[test]
    fn test_where_like() {
        let stmt = parse_sql("SELECT * FROM t WHERE name LIKE '%张%'").unwrap();
        if let Statement::Select { filter: Some(Expr::Like { expr, pattern }), .. } = stmt {
            assert_eq!(*expr, Expr::Column("name".into()));
            assert_eq!(pattern, "%张%");
        } else { panic!("expected LIKE"); }
    }

    #[test] fn test_delete_where() {
        let s = parse_sql("DELETE FROM users WHERE id = 1").unwrap();
        assert!(matches!(s, Statement::Delete { .. }));
    }
    #[test] fn test_insert_full() {
        let s = parse_sql("INSERT INTO users (id, name) VALUES (1, 'Alice')").unwrap();
        match s {
            Statement::Insert { table, columns, rows } => {
                assert_eq!(table, "users");
                assert_eq!(columns, vec!["id".to_string(), "name".to_string()]);
                assert_eq!(rows, vec![vec![
                    Expr::Literal(LitValue::Number(1)),
                    Expr::Literal(LitValue::Str("Alice".to_string())),
                ]]);
            }
            other => panic!("expected Insert, got {:?}", other),
        }
    }

    #[test] fn test_create_table() {
        let s = parse_sql("CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(50))").unwrap();
        match s {
            Statement::CreateTable { name, columns, checks } => {
                assert_eq!(name, "users");
                assert!(checks.is_empty());
                assert_eq!(columns.len(), 2);
                assert_eq!(columns[0].name, "id");
                assert_eq!(columns[0].data_type, DataType::Int);
                assert!(columns[0].primary_key);
                assert_eq!(columns[1].name, "name");
                assert_eq!(columns[1].data_type, DataType::Varchar(50));
                assert!(!columns[1].primary_key);
            }
            other => panic!("expected CreateTable, got {:?}", other),
        }
    }

    #[test]
    fn test_update_with_where() {
        let s = parse_sql("UPDATE users SET name = 'Bob', age = 20 WHERE id = 1").unwrap();
        match s {
            Statement::Update { table, assignments, filter } => {
                assert_eq!(table, "users");
                assert_eq!(assignments, vec![
                    ("name".to_string(), Expr::Literal(LitValue::Str("Bob".into()))),
                    ("age".to_string(), Expr::Literal(LitValue::Number(20))),
                ]);
                assert!(matches!(filter, Some(Expr::BinOp { op: BinOp::Eq, .. })));
            }
            other => panic!("expected Update, got {:?}", other),
        }
    }

    #[test]
    fn test_order_by_multiple() {
        let s = parse_sql("SELECT * FROM t ORDER BY a DESC, b").unwrap();
        match s {
            Statement::Select { order_by, .. } => {
                assert_eq!(order_by, vec![
                    OrderByItem { expr: Expr::Column("a".into()), asc: false },
                    OrderByItem { expr: Expr::Column("b".into()), asc: true },
                ]);
            }
            other => panic!("expected Select, got {:?}", other),
        }
    }

    #[test]
    fn test_where_not() {
        let s = parse_sql("SELECT * FROM t WHERE NOT age > 18").unwrap();
        match s {
            Statement::Select { filter: Some(Expr::Not(inner)), .. } => {
                assert!(matches!(*inner, Expr::BinOp { op: BinOp::Gt, .. }), "got {:?}", inner);
            }
            other => panic!("expected NOT, got {:?}", other),
        }

        let s = parse_sql("SELECT * FROM t WHERE NOT a IS NULL AND b = 2").unwrap();
        match s {
            Statement::Select { filter: Some(Expr::And(l, r)), .. } => {
                assert!(matches!(*l, Expr::Not(_)), "got {:?}", l);
                assert!(matches!(*r, Expr::BinOp { op: BinOp::Eq, .. }), "got {:?}", r);
            }
            other => panic!("expected And, got {:?}", other),
        }
    }

    #[test]
    fn test_insert_null_value() {
        let s = parse_sql("INSERT INTO t (id, name) VALUES (1, NULL)").unwrap();
        match s {
            Statement::Insert { rows, .. } => {
                assert_eq!(rows, vec![vec![
                    Expr::Literal(LitValue::Number(1)),
                    Expr::Literal(LitValue::Null),
                ]]);
            }
            other => panic!("expected Insert, got {:?}", other),
        }
    }
    #[test]
    fn test_insert_multi_row_parses() {
        let s = parse_sql("INSERT INTO t (id, name) VALUES (1, 'A'), (2, 'B')").unwrap();
        match s {
            Statement::Insert { columns, rows, .. } => {
                assert_eq!(columns, vec!["id".to_string(), "name".to_string()]);
                assert_eq!(rows.len(), 2, "只有一个逗号却切出了 {} 行", rows.len());
                assert_eq!(rows[0], vec![
                    Expr::Literal(LitValue::Number(1)),
                    Expr::Literal(LitValue::Str("A".to_string())),
                ]);
                assert_eq!(rows[1], vec![
                    Expr::Literal(LitValue::Number(2)),
                    Expr::Literal(LitValue::Str("B".to_string())),
                ]);
            }
            other => panic!("expected Insert, got {:?}", other),
        }
    }

    #[test]
    fn test_is_null_and_is_not_null() {
        let s = parse_sql("SELECT * FROM t WHERE remark IS NULL").unwrap();
        match s {
            Statement::Select { filter: Some(Expr::IsNull { expr, negated }), .. } => {
                assert_eq!(*expr, Expr::Column("remark".into()));
                assert!(!negated);
            }
            other => panic!("expected Select with IS NULL, got {:?}", other),
        }

        let s = parse_sql("SELECT * FROM t WHERE remark IS NOT NULL").unwrap();
        match s {
            Statement::Select { filter: Some(Expr::IsNull { negated, .. }), .. } => {
                assert!(negated);
            }
            other => panic!("expected Select with IS NOT NULL, got {:?}", other),
        }
    }

    #[test]
    fn test_update_set_null() {
        let s = parse_sql("UPDATE t SET name = NULL WHERE id = 1").unwrap();
        match s {
            Statement::Update { assignments, .. } => {
                assert_eq!(assignments, vec![
                    ("name".to_string(), Expr::Literal(LitValue::Null)),
                ]);
            }
            other => panic!("expected Update, got {:?}", other),
        }
    }
    #[test]
    fn test_qualified_column_in_select_and_where() {
        let stmt = parse_sql("SELECT users.id, users.name FROM users WHERE users.id = 1").unwrap();
        match stmt {
            Statement::Select { columns, filter: Some(Expr::BinOp { left, op, .. }), .. } => {
                assert_eq!(columns, vec![
                    SelectItem::TableColumn { table: "users".into(), col: "id".into() },
                    SelectItem::TableColumn { table: "users".into(), col: "name".into() },
                ]);
                assert_eq!(*left, Expr::QualifiedColumn { table: "users".into(), col: "id".into() });
                assert_eq!(op, BinOp::Eq);
            }
            other => panic!("expected qualified columns, got {:?}", other),
        }
    }

    #[test]
    fn test_join_one_clause() {
        let stmt = parse_sql(
            "SELECT * FROM logs JOIN materials ON logs.material_code = materials.material_code").unwrap();
        assert_eq!(stmt, Statement::Select {
            distinct: false,
            columns: vec![SelectItem::Star],
            table: "logs".into(),
            filter: None,
            joins: vec![JoinClause {
                table: "materials".into(),
                left_col: "logs.material_code".into(),
                right_col: "materials.material_code".into(),
            }],
            group_by: vec![],
            order_by: vec![],
            limit: None,
            having: None,
        });
    }
    #[test]
    fn test_aggregate_and_group_by() {
        let s = parse_sql(
            "SELECT dept, COUNT(*), SUM(amount), AVG(price) FROM sales GROUP BY dept").unwrap();
        match s {
            Statement::Select { columns, group_by, .. } => {
                assert_eq!(group_by, vec!["dept".to_string()]);
                assert_eq!(columns, vec![
                    SelectItem::Column("dept".into()),
                    SelectItem::Aggregate { func: AggFunc::Count, column: "*".into() },
                    SelectItem::Aggregate { func: AggFunc::Sum, column: "amount".into() },
                    SelectItem::Aggregate { func: AggFunc::Avg, column: "price".into() },
                ]);
            }
            other => panic!("expected Select, got {:?}", other),
        }
    }

    #[test]
    fn test_agg_star_only_for_count() {
        let err = parse_sql("SELECT SUM(*) FROM t").unwrap_err();
        assert!(err.contains("COUNT(*)"), "got: {}", err);
    }
    #[test]
    fn test_limit() {
        let s = parse_sql("SELECT * FROM t LIMIT 3").unwrap();
        match s {
            Statement::Select { limit, .. } => assert_eq!(limit, Some(3)),
            other => panic!("got {:?}", other),
        }
        let s = parse_sql("SELECT * FROM t LIMIT 0").unwrap();
        match s {
            Statement::Select { limit, .. } => assert_eq!(limit, Some(0)),
            other => panic!("got {:?}", other),
        }
    }
    #[test]
    fn test_having_parses_aggregate() {
        let s = parse_sql(
            "SELECT dept, SUM(amount) FROM t GROUP BY dept HAVING SUM(amount) > 100").unwrap();
        match s {
            Statement::Select { having: Some(h), .. } => assert_eq!(
                h,
                Expr::BinOp {
                    left: Box::new(Expr::Aggregate { func: AggFunc::Sum, column: "amount".into() }),
                    op: BinOp::Gt,
                    right: Box::new(Expr::Literal(LitValue::Number(100))),
                }
            ),
            other => panic!("got {:?}", other),
        }

        let s = parse_sql(
            "SELECT dept FROM t GROUP BY dept HAVING COUNT(*) > 1").unwrap();
        match s {
            Statement::Select { having: Some(Expr::BinOp { left, .. }), .. } => {
                assert_eq!(*left, Expr::Aggregate { func: AggFunc::Count, column: "*".into() });
            }
            other => panic!("got {:?}", other),
        }

        let s = parse_sql("SELECT dept FROM t GROUP BY dept").unwrap();
        match s {
            Statement::Select { having, .. } => assert_eq!(having, None),
            other => panic!("got {:?}", other),
        }
    }
    #[test]
    fn test_order_by_aggregate_and_qualified() {
        let s = parse_sql(
            "SELECT dept, SUM(amount) FROM t GROUP BY dept ORDER BY SUM(amount) DESC").unwrap();
        match s {
            Statement::Select { order_by, .. } => assert_eq!(order_by, vec![
                OrderByItem {
                    expr: Expr::Aggregate { func: AggFunc::Sum, column: "amount".into() },
                    asc: false,
                },
            ]),
            other => panic!("got {:?}", other),
        }

        let s = parse_sql("SELECT * FROM t ORDER BY t.id DESC, name").unwrap();
        match s {
            Statement::Select { order_by, .. } => assert_eq!(order_by, vec![
                OrderByItem {
                    expr: Expr::QualifiedColumn { table: "t".into(), col: "id".into() },
                    asc: false,
                },
                OrderByItem { expr: Expr::Column("name".into()), asc: true },
            ]),
            other => panic!("got {:?}", other),
        }
    }
    #[test]
    fn test_distinct_parses() {
        let s = parse_sql("SELECT DISTINCT dept FROM t").unwrap();
        match s {
            Statement::Select { distinct, columns, .. } => {
                assert!(distinct);
                assert_eq!(columns, vec![SelectItem::Column("dept".into())]);
            }
            other => panic!("got {:?}", other),
        }

        let s = parse_sql("SELECT dept FROM t").unwrap();
        match s {
            Statement::Select { distinct, .. } => assert!(!distinct),
            other => panic!("got {:?}", other),
        }
    }
    #[test]
    fn test_access_control_parses() {
        match parse_sql("GRANT SELECT ON users TO alice").unwrap() {
            Statement::Grant { privs, table, user } => {
                assert_eq!(privs, vec![Priv::Select]);
                assert_eq!(table, "users");
                assert_eq!(user, "alice");
            }
            other => panic!("expected Grant, got {:?}", other),
        }

        match parse_sql("GRANT SELECT, INSERT ON users TO alice").unwrap() {
            Statement::Grant { privs, .. } => assert_eq!(privs, vec![Priv::Select, Priv::Insert]),
            other => panic!("expected Grant, got {:?}", other),
        }

        match parse_sql("GRANT ALL ON users TO alice").unwrap() {
            Statement::Grant { privs, .. } => assert_eq!(
                privs,
                vec![Priv::Select, Priv::Insert, Priv::Update, Priv::Delete]
            ),
            other => panic!("expected Grant, got {:?}", other),
        }

        assert!(matches!(
        parse_sql("REVOKE SELECT ON users FROM alice").unwrap(),
        Statement::Revoke { .. }
    ));

        assert_eq!(
            parse_sql("CREATE USER alice PASSWORD 's3cret'").unwrap(),
            Statement::CreateUser { name: "alice".into(), password: "s3cret".into() }
        );

        assert!(parse_sql("CREATE USER bob PASSWORD 123").is_err());
    }

    #[test]
    fn test_show_databases() {
        assert_eq!(parse_sql("SHOW DATABASES").unwrap(), Statement::ShowDatabases);
        assert_eq!(parse_sql("show databases").unwrap(), Statement::ShowDatabases);
        assert_eq!(parse_sql("SHOW TABLES").unwrap(), Statement::ShowTables);

        // 只认 TABLES / DATABASES，其它词要报错而不是静默放过
        let err = parse_sql("SHOW DATABASE").unwrap_err();
        assert!(err.contains("expected TABLES or DATABASES"), "got: {}", err);
        let err = parse_sql("SHOW COLUMNS FROM t").unwrap_err();
        assert!(err.contains("expected TABLES or DATABASES"), "got: {}", err);
    }
}
