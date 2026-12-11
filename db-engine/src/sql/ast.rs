#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        checks: Vec<Expr>,
    },
    DropTable {
        name: String,
    },
    DropView {
        name: String,
    },
    DropUser {
        name: String,
    },
    Insert {
        table: String,
        columns: Vec<String>,
        rows: Vec<Vec<Expr>>,
    },
    Select {
        distinct: bool,
        columns: Vec<SelectItem>,
        table: String,
        joins: Vec<JoinClause>,
        filter: Option<Expr>,
        group_by: Vec<String>,
        having: Option<Expr>,
        order_by: Vec<OrderByItem>,
        limit: Option<usize>,
    },
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    Begin,
    Commit,
    Rollback,
    CreateUser { name: String, password: String },
    Login { name: String, password: String },
    Grant { privs: Vec<Priv>, table: String, user: String },
    Revoke { privs: Vec<Priv>, table: String, user: String },
    CreateDatabase { name: String },
    DropDatabase {
        name: String,
    },
    Use { name: String },
    CreateView { name: String, query: Box<Statement> },
    ShowTables,
    ShowDatabases,
    DescribeTable { name: String },
    TruncateTable { name: String },
    AlterTable { table: String, action: AlterAction },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterAction {
    RenameColumn { from: String, to: String },
    SetDefault { column: String, value: LitValue },
    DropDefault { column: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Star,
    Column(String),
    TableColumn { table: String, col: String },
    Aggregate { func: AggFunc, column: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AggFunc {
    Sum, Count, Avg, Min, Max,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    pub expr: Expr,
    pub asc: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinClause {
    pub table: String,
    pub left_col: String,
    pub right_col: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub primary_key: bool,
    pub not_null: bool,
    pub unique: bool,
    pub default: Option<LitValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DataType {
    Int,
    Varchar(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Column(String),
    QualifiedColumn { table: String, col: String },
    Literal(LitValue),
    BinOp { left: Box<Expr>, op: BinOp, right: Box<Expr> },
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Like { expr: Box<Expr>, pattern: String },
    IsNull { expr: Box<Expr>, negated: bool },
    Not(Box<Expr>),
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

/// 判断表达式里有没有聚合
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

/// 把表达式还原成 SQL 文本
pub fn expr_to_sql(e: &Expr) -> String {
    match e {
        Expr::Column(name) => name.clone(),
        Expr::QualifiedColumn { table, col } => format!("{}.{}", table, col),
        Expr::Literal(LitValue::Number(n)) => n.to_string(),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priv {
    Select,
    Insert,
    Update,
    Delete,
}
