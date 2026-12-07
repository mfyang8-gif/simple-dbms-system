// src/sql/ast.rs

/// 一条 SQL 语句解析后的顶层表示
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(50))
    ///
    /// `checks` 是表级 CHECK 条件列表：列级写法 `age INT CHECK (age >= 18)`
    /// 和独立写法 `CHECK (start_date <= end_date)` 都归到这里统一存。
    /// 之所以不在 `ColumnDef` 上挂一个 check，是因为 CHECK 可以跨列，
    /// 挂在单列上表达不了 `a <= b` 这种约束。
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        checks: Vec<Expr>,
    },
    /// DROP TABLE users
    /// DROP TABLE users
    DropTable {
        name: String,
    },
    /// DROP VIEW v —— 只删视图定义，不碰基表数据
    DropView {
        name: String,
    },
    /// DROP USER bob
    DropUser {
        name: String,
    },

    
    /// INSERT INTO users (id, name) VALUES (1, 'Alice')
    /// INSERT INTO users (id, name) VALUES (1, 'Alice'), (2, 'Bob')
    Insert {
        table: String,
        columns: Vec<String>,       // 空 = 全列
        /// 外层 = 行，内层 = 这一行的值。
        /// 单行插入就是 `rows.len() == 1`，不额外设变体。
        rows: Vec<Vec<Expr>>,
    },
    /// SELECT name, age FROM users WHERE age > 18
    Select {
        distinct: bool,
        columns: Vec<SelectItem>,
        table: String,
        joins: Vec<JoinClause>,
        filter: Option<Expr>,
        group_by: Vec<String>,
        /// HAVING：对"分组后的每一组"再过滤。
        /// 与 WHERE 的区别：WHERE 在分组前、作用于原始行；HAVING 在分组后、作用于每组的聚合值。
        /// 注意 None ≠ "无条件"，而是"没写 HAVING"；写了就一定在 aggregate 分支执行。
        having: Option<Expr>,
        order_by: Vec<OrderByItem>,
        
        /// LIMIT n；None = 不限。用 Option 而不是 0 表示"不限"，
        /// 因为 LIMIT 0 是合法语句，含义是"返回 0 行"，两者不能混。
        limit: Option<usize>,
    },
    /// UPDATE users SET name = 'Bob' WHERE id = 1
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    /// DELETE FROM users WHERE id = 1
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    /// BEGIN / COMMIT / ROLLBACK
    Begin,
    Commit,
    Rollback,
    CreateUser { name: String, password: String },
    Login { name: String, password: String },
    Grant { privs: Vec<Priv>, table: String, user: String },
    Revoke { privs: Vec<Priv>, table: String, user: String },
    /// CREATE DATABASE shop
    CreateDatabase { name: String },
    /// DROP DATABASE shop
    DropDatabase {
        name: String,
    },
    /// USE shop —— 切换本会话的当前库（不是全局！）
    Use { name: String },
    /// CREATE VIEW v AS SELECT ...
    /// query 必须是 Statement::Select（Box 是必须的：枚举递归自引用，不加会报 E0072）
    CreateView { name: String, query: Box<Statement> },
    /// SHOW TABLES
    ShowTables,
    /// DESCRIBE t —— 列与视图共用，执行期再区分
    DescribeTable { name: String },
    /// TRUNCATE TABLE t —— 语义上等价于无 WHERE 的 DELETE，不重置自增计数
    TruncateTable { name: String },
    /// ALTER TABLE t ... —— 只覆盖"改元数据"的三种形态，其余在执行/解析期拒绝
    AlterTable { table: String, action: AlterAction },
}

/// ALTER TABLE 的动作。只做不需要动数据的三种：
/// 改列名、设默认值、删默认值——它们都不碰已有行的字节布局。
#[derive(Debug, Clone, PartialEq)]
pub enum AlterAction {
    RenameColumn { from: String, to: String },
    SetDefault { column: String, value: LitValue },
    DropDefault { column: String },
}

/// SELECT 列表里的每一项
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Star,                                    // *
    Column(String),                          // name
    TableColumn { table: String, col: String }, // users.name
    Aggregate { func: AggFunc, column: String }, // SUM(qty)
}

/// 聚合函数类型
#[derive(Debug, Clone, PartialEq)]
pub enum AggFunc {
    Sum, Count, Avg, Min, Max,
}

/// ORDER BY 的一项：排序键 + 方向
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    /// 排序键用 Expr 而不是 String，是为了让 `ORDER BY SUM(amount)`
    /// 和 `HAVING SUM(amount) > 100` 共用同一套表达式解析——
    /// 同一个 SQL 概念（聚合调用）在 AST 里只有一种表示。
    pub expr: Expr,
    pub asc: bool,   // true = ASC（默认），false = DESC
}

/// JOIN 子句
#[derive(Debug, Clone, PartialEq)]
pub struct JoinClause {
    pub table: String,
    pub left_col: String,    // logs.material_code
    pub right_col: String,   // materials.material_code
}

/// 列定义（CREATE TABLE 里用）
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub primary_key: bool,
    pub not_null: bool,
    /// UNIQUE 约束（与主键互斥：主键已隐含唯一）
    pub unique: bool,
    /// DEFAULT 值；None = 没写 DEFAULT。目前只支持字面量（数字 / 字符串）
    pub default: Option<LitValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DataType {
    Int,
    Varchar(usize),
}

/// 表达式（WHERE 条件、VALUES 里的值、SET 右边的值等）
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Column(String),                              // 列引用: age
    QualifiedColumn { table: String, col: String }, // 限定列: users.age
    Literal(LitValue),                           // 字面量
    BinOp { left: Box<Expr>, op: BinOp, right: Box<Expr> }, // 比较: age > 18
    And(Box<Expr>, Box<Expr>),                   // 逻辑与
    Or(Box<Expr>, Box<Expr>),                    // 逻辑或
    Like { expr: Box<Expr>, pattern: String },   // LIKE '%张%'
    /// IS NULL / IS NOT NULL——NULL 参与比较永远是 unknown，只能这样单独判断
    IsNull { expr: Box<Expr>, negated: bool },
    /// NOT expr——取反；unknown 取反后仍是 unknown（三值逻辑）
    Not(Box<Expr>),
    /// 表达式里的聚合函数调用：HAVING SUM(amount) > 100 的左边。
    /// 只允许出现在 HAVING 里；WHERE 里写 SUM(...) 会在执行期报错
    /// （语义上就不成立：WHERE 求值时还没有"组"）。
    Aggregate { func: AggFunc, column: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum LitValue {
    Number(i64),
    Str(String),
    Null,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BinOp {
    Eq, Neq, Lt, Le, Gt, Ge,
}

/// 表达式里有没有聚合函数。
///
/// CHECK 约束里不允许写聚合：约束是"对每一行成立"，而聚合是"对一组算一个值"，
/// 两者语义上打架。在解析阶段就拦掉，免得等到插入时才报一个看不懂的列名错误。
pub fn expr_contains_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Aggregate { .. } => true,
        Expr::Column(_) | Expr::QualifiedColumn { .. } | Expr::Literal(_) => false,
        Expr::BinOp { left, right, .. } => {
            expr_contains_aggregate(left) || expr_contains_aggregate(right)
        }
        Expr::And(a, b) | Expr::Or(a, b) => {
            expr_contains_aggregate(a) || expr_contains_aggregate(b)
        }
        Expr::Not(a) => expr_contains_aggregate(a),
        Expr::Like { expr, .. } | Expr::IsNull { expr, .. } => expr_contains_aggregate(expr),
    }
}

/// 把表达式还原成 SQL 文本，供 Catalog 持久化。
///
/// 为什么存文本而不是 AST 二进制：AST 里每加一个变体，二进制格式就要跟着改一次，
/// 而文本只要 lexer/parser 能读回来就永远兼容。代价是打开表时要重新解析一遍
/// （每张表一次，不在每行上）。
///
/// 所有二元/逻辑节点一律输出括号形式，避免"重新解析时优先级变了"这种坑；
/// 括号在 `parse_primary` 里是被支持的。
pub fn expr_to_sql(e: &Expr) -> String {
    match e {
        Expr::Column(name) => name.clone(),
        Expr::QualifiedColumn { table, col } => format!("{}.{}", table, col),
        Expr::Literal(LitValue::Number(n)) => n.to_string(),
        // 单引号按 SQL 习惯双写转义，lexer 那边认这个规则
        Expr::Literal(LitValue::Str(s)) => format!("'{}'", s.replace('\'', "''")),
        Expr::Literal(LitValue::Null) => "NULL".to_string(),
        Expr::BinOp { left, op, right } => {
            let op = match op {
                BinOp::Eq => "=",
                BinOp::Neq => "!=",
                BinOp::Lt => "<",
                BinOp::Le => "<=",
                BinOp::Gt => ">",
                BinOp::Ge => ">=",
            };
            format!("({} {} {})", expr_to_sql(left), op, expr_to_sql(right))
        }
        Expr::And(a, b) => format!("({} AND {})", expr_to_sql(a), expr_to_sql(b)),
        Expr::Or(a, b) => format!("({} OR {})", expr_to_sql(a), expr_to_sql(b)),
        Expr::Not(a) => format!("(NOT {})", expr_to_sql(a)),
        Expr::Like { expr, pattern } => {
            format!("({} LIKE '{}')", expr_to_sql(expr), pattern.replace('\'', "''"))
        }
        Expr::IsNull { expr, negated } => {
            format!("({} IS {}NULL)", expr_to_sql(expr), if *negated { "NOT " } else { "" })
        }
        Expr::Aggregate { func, column } => {
            let f = match func {
                AggFunc::Sum => "SUM",
                AggFunc::Count => "COUNT",
                AggFunc::Avg => "AVG",
                AggFunc::Min => "MIN",
                AggFunc::Max => "MAX",
            };
            format!("{}({})", f, column)
        }
    }
}

/// 表级权限。四个变体都是"无数据"的，所以可以 Copy。
/// Eq 是 PartialEq 的加强版：声明"相等"满足自反/对称/传递，放进 HashSet 需要它。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priv {
    Select,
    Insert,
    Update,
    Delete,
}