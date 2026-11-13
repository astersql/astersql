// Copyright 2026 AsterSQL.
//! The deliberately bounded PostgreSQL catalog SELECT grammar.
//! Parsing builds expressions, never freezes catalog rows at Parse time.

pub(crate) type ParseResult<T> = Result<T, (&'static str, String)>;
fn syntax(message: &str) -> (&'static str, String) {
    ("42601", message.into())
}
fn unsupported(message: &str) -> (&'static str, String) {
    ("0A000", message.into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Token {
    Word(String),
    Quoted(String),
    String(String),
    Number(String),
    Parameter(usize),
    Symbol(char),
    Cast,
    NotRegex,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Expr {
    Column(Vec<String>),
    Null,
    Parameter(usize),
    Integer(i64),
    Boolean(bool),
    Text(String),
    Call(Vec<String>, Vec<Expr>),
    Cast(Box<Expr>, CastType),
    Arithmetic(Box<Expr>, char, Box<Expr>),
    Subscript(Box<Expr>, Box<Expr>),
    RecordField(Box<Expr>, String),
    Equal(Box<Expr>, Box<Expr>),
    Regex(Box<Expr>, Box<Expr>),
    Like(Box<Expr>, Box<Expr>),
    Compare(Box<Expr>, CompareOp, Box<Expr>),
    In(Box<Expr>, Vec<Expr>),
    Any(Box<Expr>, Box<Expr>),
    ArrayUnnest {
        input: Box<Expr>,
        projection: Box<Expr>,
    },
    ArraySubquery(Box<Select>),
    InSubquery(Box<Expr>, Box<Select>),
    ScalarSubquery(Box<Select>),
    ArrayAgg(Box<Expr>, Vec<Ordering>),
    CountRows,
    RowNumber {
        partition: Vec<String>,
        order: Vec<String>,
        descending: bool,
    },
    TypedLiteral(Box<Expr>, u8, usize),
    Not(Box<Expr>),
    IsNull(Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    NotNull(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Case {
        condition: Box<Expr>,
        yes: Box<Expr>,
        no: Box<Expr>,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompareOp {
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CastType {
    Name,
    Boolean,
    InternalChar,
    Char,
    Bigint,
    Integer,
    Smallint,
    Varchar,
    Text,
    Oid,
    Xid,
    Regclass,
    OperatorName,
    TypeName,
    NamespaceName,
    ProcedureName,
    Regproc,
    IntArray,
    Int2Array,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Projection {
    pub(crate) expr: Expr,
    pub(crate) name: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Relation {
    pub(crate) function: Option<TableFunction>,
    pub(crate) cte_id: Option<usize>,
    pub(crate) name: String,
    pub(crate) alias: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TableFunction {
    pub(crate) expr: Expr,
    pub(crate) columns: Vec<String>,
    pub(crate) ordinality: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Join {
    pub(crate) left: bool,
    pub(crate) natural: bool,
    pub(crate) using: Vec<String>,
    pub(crate) relation: Relation,
    pub(crate) on: Expr,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ordering {
    pub(crate) expr: Expr,
    pub(crate) descending: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cte {
    pub(crate) id: usize,
    pub(crate) derived: bool,
    pub(crate) query: Select,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Select {
    pub(crate) ctes: Vec<Cte>,
    pub(crate) distinct: bool,
    pub(crate) unions: Vec<(bool, Select)>,
    pub(crate) projections: Vec<Projection>,
    pub(crate) from: Relation,
    pub(crate) joins: Vec<Join>,
    pub(crate) filter: Option<Expr>,
    pub(crate) order: Vec<Ordering>,
    pub(crate) limit: Option<usize>,
}

pub(crate) fn lex(sql: &str) -> ParseResult<Vec<Token>> {
    lex_with_catalog_escapes(sql, false)
}

fn lex_with_catalog_escapes(sql: &str, decode_escapes: bool) -> ParseResult<Vec<Token>> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i..].starts_with(b"--") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i..].starts_with(b"/*") {
            i += 2;
            let mut depth = 1;
            while i < b.len() && depth > 0 {
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return Err(syntax("unterminated comment"));
            }
            continue;
        }
        let escape = decode_escapes && matches!(b[i], b'e' | b'E') && b.get(i + 1) == Some(&b'\'');
        if escape || matches!(b[i], b'\'' | b'"') {
            i += usize::from(escape);
            let quote = b[i];
            i += 1;
            let mut value = String::new();
            let mut start = i;
            loop {
                if i == b.len() {
                    return Err(syntax("unterminated quoted token"));
                }
                if escape && b[i] == b'\\' {
                    value.push_str(&sql[start..i]);
                    let escaped = match b.get(i + 1) {
                        Some(b'n') => '\n',
                        Some(b'r') => '\r',
                        Some(b't') => '\t',
                        Some(b'b') => '\u{0008}',
                        Some(b'f') => '\u{000c}',
                        Some(b'\\') => '\\',
                        Some(b'\'') => '\'',
                        _ => return Err(unsupported("unsupported catalog escape literal")),
                    };
                    value.push(escaped);
                    i += 2;
                    start = i;
                } else if b[i] == quote {
                    value.push_str(&sql[start..i]);
                    i += 1;
                    if b.get(i) == Some(&quote) {
                        value.push(quote as char);
                        i += 1;
                        start = i;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(if quote == b'"' {
                Token::Quoted(value)
            } else {
                Token::String(value)
            });
            continue;
        }
        if b[i..].starts_with(b"::") {
            out.push(Token::Cast);
            i += 2;
            continue;
        }
        if b[i..].starts_with(b"!~") {
            out.push(Token::NotRegex);
            i += 2;
            continue;
        }
        if b[i].is_ascii_alphabetic() || b[i] == b'_' || b[i] >= 128 {
            let start = i;
            i += 1;
            while i < b.len()
                && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'$') || b[i] >= 128)
            {
                i += 1;
            }
            out.push(Token::Word(sql[start..i].to_lowercase()));
            continue;
        }
        if b[i] == b'$' {
            i += 1;
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let index = sql[start..i]
                .parse::<usize>()
                .map_err(|_| ("42P02", "invalid catalog parameter index".into()))?;
            if !(1..=32767).contains(&index) {
                return Err(("42P02", "catalog parameter index out of range".into()));
            }
            if b.get(i)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
            {
                return Err(syntax("parameter marker is part of an identifier"));
            }
            out.push(Token::Parameter(index - 1));
            continue;
        }
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            // Keep the magnitude lexical until ownership is established. A
            // native function may contain the magnitude of i64::MIN (or a
            // numeric literal outside bigint) without being a catalog query.
            out.push(Token::Number(sql[start..i].to_owned()));
            continue;
        }
        if b[i].is_ascii() {
            out.push(Token::Symbol(b[i] as char));
            i += 1;
        } else {
            return Err(syntax("invalid token"));
        }
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
    casts: usize,
    predicates: usize,
    query_depth: usize,
    next_cte: usize,
    constant_select: bool,
    cte_scope: Vec<(String, usize)>,
    shadowed: Vec<String>,
}
impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }
    fn word(&mut self, word: &str) -> bool {
        if self.peek() == Some(&Token::Word(word.into())) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn symbol(&mut self, c: char) -> bool {
        if self.peek() == Some(&Token::Symbol(c)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn require_word(&mut self, word: &str) -> ParseResult<()> {
        if self.word(word) {
            Ok(())
        } else {
            Err(syntax(&format!("expected {word}")))
        }
    }
    fn require_symbol(&mut self, c: char) -> ParseResult<()> {
        if self.symbol(c) {
            Ok(())
        } else {
            Err(syntax(&format!("expected {c}")))
        }
    }
    fn identifier(&mut self) -> ParseResult<String> {
        match self.peek().cloned() {
            Some(Token::Word(s) | Token::Quoted(s)) => {
                self.pos += 1;
                Ok(s)
            }
            _ => Err(syntax("expected identifier")),
        }
    }
    fn path(&mut self) -> ParseResult<Vec<String>> {
        let mut path = vec![self.identifier()?];
        while self.symbol('.') {
            path.push(self.identifier()?);
        }
        Ok(path)
    }
    fn predicate_budget(&mut self) -> ParseResult<()> {
        self.predicates += 1;
        if self.predicates > 128 {
            return Err(unsupported("too many catalog predicate terms"));
        }
        Ok(())
    }
    // SQL precedence: scalar/cast, comparison, NOT, AND, then OR.
    fn expr(&mut self) -> ParseResult<Expr> {
        let mut expr = self.conjunction()?;
        while self.word("or") {
            self.predicate_budget()?;
            expr = Expr::Or(Box::new(expr), Box::new(self.conjunction()?));
        }
        Ok(expr)
    }
    fn conjunction(&mut self) -> ParseResult<Expr> {
        let mut expr = self.negation()?;
        while self.word("and") {
            self.predicate_budget()?;
            expr = Expr::And(Box::new(expr), Box::new(self.negation()?));
        }
        Ok(expr)
    }
    fn negation(&mut self) -> ParseResult<Expr> {
        if self.word("not") {
            self.predicate_budget()?;
            if self.depth == 64 {
                return Err(unsupported("catalog expression nesting is too deep"));
            }
            self.depth += 1;
            let result = self.negation();
            self.depth -= 1;
            return result.map(|expr| Expr::Not(Box::new(expr)));
        }
        self.comparison()
    }
    // RetrieveColumns joins (attrelid, attnum) to (adrelid, adnum).
    // A two-field row equality is exactly the SQL conjunction of the two
    // scalar equalities, including false/unknown precedence. Keep other row
    // operators and widths outside this bounded grammar.
    fn tuple_start(&self) -> bool {
        if self.peek() != Some(&Token::Symbol('(')) {
            return false;
        }
        let mut depth = 0usize;
        let mut comma = false;
        for token in &self.tokens[self.pos..] {
            match token {
                Token::Symbol('(') => depth += 1,
                Token::Symbol(')') => {
                    depth -= 1;
                    if depth == 0 {
                        return comma;
                    }
                }
                Token::Word(w) if depth == 1 && matches!(w.as_str(), "select" | "with") => {
                    return false;
                }
                Token::Symbol(',') if depth == 1 => comma = true,
                _ => {}
            }
        }
        false
    }
    fn tuple_pair(&mut self) -> ParseResult<(Expr, Expr)> {
        self.require_symbol('(')?;
        let first = self.atom()?;
        if !self.symbol(',') {
            return Err(unsupported("catalog row equality requires two fields"));
        }
        let second = self.atom()?;
        if !self.symbol(')') {
            return Err(unsupported("catalog row equality requires two fields"));
        }
        Ok((first, second))
    }
    fn tuple_equality(&mut self) -> ParseResult<Expr> {
        if self.depth == 64 {
            return Err(unsupported("catalog expression nesting is too deep"));
        }
        self.depth += 1;
        let result = (|| {
            let (left_a, left_b) = self.tuple_pair()?;
            if !self.symbol('=') {
                return Err(unsupported("catalog row comparison supports only equality"));
            }
            let (right_a, right_b) = self.tuple_pair()?;
            for _ in 0..3 {
                self.predicate_budget()?;
            }
            Ok(Expr::And(
                Box::new(Expr::Equal(Box::new(left_a), Box::new(right_a))),
                Box::new(Expr::Equal(Box::new(left_b), Box::new(right_b))),
            ))
        })();
        self.depth -= 1;
        result
    }
    fn comparison(&mut self) -> ParseResult<Expr> {
        if self.tuple_start() {
            return self.tuple_equality();
        }
        let mut expr = self.scalar()?;
        if self.symbol('=') {
            self.predicate_budget()?;
            expr = if self.word("any") {
                self.require_symbol('(')?;
                let input = self.expr()?;
                self.require_symbol(')')?;
                Expr::Any(Box::new(expr), Box::new(input))
            } else {
                Expr::Equal(Box::new(expr), Box::new(self.scalar()?))
            };
        } else if matches!(self.peek(), Some(Token::Symbol('~') | Token::NotRegex))
            || (self.tokens.get(self.pos + 1) == Some(&Token::Symbol('(')) && self.word("operator"))
        {
            let negate = self.peek() == Some(&Token::NotRegex);
            if negate {
                self.pos += 1;
            } else if !self.symbol('~') {
                self.require_symbol('(')?;
                self.require_word("pg_catalog")?;
                self.require_symbol('.')?;
                self.require_symbol('~')?;
                self.require_symbol(')')?;
            }
            self.predicate_budget()?;
            let pattern = self.scalar()?;
            if self.word("collate") && self.path()? != ["pg_catalog", "default"] {
                return Err(unsupported("unsupported catalog regex collation"));
            }
            expr = Expr::Regex(Box::new(expr), Box::new(pattern));
            if negate {
                expr = Expr::Not(Box::new(expr));
            }
        } else if self.word("like") {
            self.predicate_budget()?;
            expr = Expr::Like(Box::new(expr), Box::new(self.scalar()?));
        } else if self.symbol('<') {
            self.predicate_budget()?;
            let op = if self.symbol('>') {
                CompareOp::NotEqual
            } else if self.symbol('=') {
                CompareOp::LessEqual
            } else {
                CompareOp::Less
            };
            expr = Expr::Compare(Box::new(expr), op, Box::new(self.scalar()?));
        } else if self.symbol('>') {
            self.predicate_budget()?;
            let op = if self.symbol('=') {
                CompareOp::GreaterEqual
            } else {
                CompareOp::Greater
            };
            expr = Expr::Compare(Box::new(expr), op, Box::new(self.scalar()?));
        } else if self.symbol('!') {
            self.require_symbol('=')?;
            self.predicate_budget()?;
            expr = Expr::Compare(
                Box::new(expr),
                CompareOp::NotEqual,
                Box::new(self.scalar()?),
            );
        } else if self.word("is") {
            self.predicate_budget()?;
            let not = self.word("not");
            self.require_word("null")?;
            expr = if not {
                Expr::NotNull(Box::new(expr))
            } else {
                Expr::IsNull(Box::new(expr))
            };
        } else {
            let not = self.word("not");
            if not || self.word("in") {
                if not {
                    self.require_word("in")?;
                }
                self.predicate_budget()?;
                self.require_symbol('(')?;
                if self.symbol(')') {
                    return Err(syntax("IN requires a nonempty constant list"));
                }
                if matches!(self.peek(), Some(Token::Word(w)) if w == "select" || w == "with") {
                    let query = self.query()?;
                    self.require_symbol(')')?;
                    expr = Expr::InSubquery(Box::new(expr), Box::new(query));
                } else {
                    let mut values = Vec::new();
                    loop {
                        let value = self.scalar()?;
                        if !constant(&value) {
                            return Err(unsupported("catalog IN requires constants"));
                        }
                        values.push(value);
                        if values.len() > 128 {
                            return Err(unsupported("too many catalog IN values"));
                        }
                        if !self.symbol(',') {
                            break;
                        }
                    }
                    self.require_symbol(')')?;
                    expr = Expr::In(Box::new(expr), values);
                }
                if not {
                    expr = Expr::Not(Box::new(expr));
                }
            }
        }
        if matches!(
            self.peek(),
            Some(Token::Symbol(
                '+' | '-' | '/' | '*' | '<' | '>' | '!' | '|' | '&' | '='
            ))
        ) {
            return Err(unsupported("unsupported catalog operator"));
        }
        Ok(expr)
    }
    fn scalar(&mut self) -> ParseResult<Expr> {
        let mut expr = self.subtract()?;
        loop {
            let op = if self.symbol('&') {
                '&'
            } else if self.symbol('|') {
                self.require_symbol('|')?;
                '|'
            } else {
                break;
            };
            self.predicate_budget()?;
            expr = Expr::Arithmetic(Box::new(expr), op, Box::new(self.subtract()?));
        }
        Ok(expr)
    }
    fn subtract(&mut self) -> ParseResult<Expr> {
        let mut expr = self.product()?;
        while self.symbol('-') {
            self.predicate_budget()?;
            expr = Expr::Arithmetic(Box::new(expr), '-', Box::new(self.product()?));
        }
        Ok(expr)
    }
    fn product(&mut self) -> ParseResult<Expr> {
        let mut expr = self.atom()?;
        loop {
            let op = if self.symbol('%') {
                '%'
            } else if self.symbol('*') {
                '*'
            } else {
                break;
            };
            self.predicate_budget()?;
            expr = Expr::Arithmetic(Box::new(expr), op, Box::new(self.atom()?));
        }
        Ok(expr)
    }
    fn atom(&mut self) -> ParseResult<Expr> {
        if self.depth == 64 {
            return Err(unsupported("catalog expression nesting is too deep"));
        }
        self.depth += 1;
        let result = self.expr_inner();
        self.depth -= 1;
        result
    }
    fn expr_inner(&mut self) -> ParseResult<Expr> {
        let mut expr = if self.word("null") {
            Expr::Null
        } else if self.word("true") {
            Expr::Boolean(true)
        } else if self.word("false") {
            Expr::Boolean(false)
        } else if matches!(self.peek(), Some(Token::Word(name)) if matches!(name.as_str(), "session_user" | "current_user" | "current_role"))
        {
            let Token::Word(name) = self.tokens[self.pos].clone() else {
                unreachable!()
            };
            self.pos += 1;
            Expr::Call(vec![name], vec![])
        } else if self.word("current_catalog") {
            Expr::Call(vec!["current_catalog".into()], vec![])
        } else if self.word("array") {
            self.require_symbol('(')?;
            let mut query = self.query()?;
            self.require_symbol(')')?;
            if query.from.name == "unnest"
                && query.from.function.is_some()
                && query.projections.len() == 1
                && query.ctes.is_empty()
                && query.joins.is_empty()
                && query.unions.is_empty()
                && query.filter.is_none()
                && query.order.is_empty()
                && query.limit.is_none()
                && !query.distinct
            {
                let function = query.from.function.unwrap();
                let Expr::Call(_, mut args) = function.expr else {
                    unreachable!()
                };
                if args.len() != 1 || function.ordinality {
                    return Err(unsupported("unsupported catalog unnest arguments"));
                }
                Expr::ArrayUnnest {
                    input: Box::new(args.remove(0)),
                    projection: Box::new(query.projections.remove(0).expr),
                }
            } else {
                Expr::ArraySubquery(Box::new(query))
            }
        } else if self.word("case") {
            let mut branches = Vec::new();
            let operand = if self.word("when") {
                None
            } else {
                let operand = self.expr()?;
                if !matches!(
                    operand,
                    Expr::Column(_)
                        | Expr::Text(_)
                        | Expr::Integer(_)
                        | Expr::Null
                        | Expr::Boolean(_)
                        | Expr::Regex(_, _)
                        | Expr::Equal(_, _)
                        | Expr::And(_, _)
                        | Expr::Or(_, _)
                        | Expr::Arithmetic(_, '&', _)
                ) {
                    return Err(unsupported("unsupported catalog simple CASE operand"));
                }
                self.require_word("when")?;
                Some(operand)
            };
            loop {
                self.predicate_budget()?;
                if branches.len() >= 32 {
                    return Err(unsupported("too many catalog CASE branches"));
                }
                let condition = self.expr()?;
                let condition = if let Some(operand) = &operand {
                    Expr::Equal(Box::new(operand.clone()), Box::new(condition))
                } else {
                    condition
                };
                self.require_word("then")?;
                let yes = self.expr()?;
                branches.push((condition, yes));
                if !self.word("when") {
                    break;
                }
            }
            let mut no = if self.word("else") {
                self.expr()?
            } else {
                Expr::Null
            };
            self.require_word("end")?;
            for (condition, yes) in branches.into_iter().rev() {
                no = Expr::Case {
                    condition: Box::new(condition),
                    yes: Box::new(yes),
                    no: Box::new(no),
                };
            }
            no
        } else if self.symbol('(') {
            let expr = if matches!(self.peek(), Some(Token::Word(w)) if w == "select" || w == "with")
            {
                Expr::ScalarSubquery(Box::new(self.query()?))
            } else {
                self.expr()?
            };
            self.require_symbol(')')?;
            expr
        } else if self.symbol('-') {
            match self.peek().cloned() {
                Some(Token::Number(n)) => {
                    self.pos += 1;
                    Expr::Integer(
                        format!("-{n}")
                            .parse()
                            .map_err(|_| syntax("integer is out of range"))?,
                    )
                }
                _ => return Err(syntax("expected integer after minus")),
            }
        } else {
            match self.peek().cloned() {
                Some(Token::Number(n)) => {
                    self.pos += 1;
                    Expr::Integer(n.parse().map_err(|_| syntax("integer is out of range"))?)
                }
                Some(Token::String(s)) => {
                    self.pos += 1;
                    Expr::Text(s)
                }
                Some(Token::Word(_) | Token::Quoted(_)) => {
                    let path = self.path()?;
                    if self.symbol('(') {
                        if (matches!(path.as_slice(), [name] if name == "count")
                            || matches!(path.as_slice(), [schema, name] if schema == "pg_catalog" && name == "count"))
                            && self.symbol('*')
                        {
                            self.require_symbol(')')?;
                            Expr::CountRows
                        } else if path.last().is_some_and(|n| n == "array_agg") {
                            let value = self.expr()?;
                            let mut order = Vec::new();
                            if self.word("order") {
                                self.require_word("by")?;
                                loop {
                                    let expr = self.expr()?;
                                    let descending = self.word("desc");
                                    if !descending {
                                        self.word("asc");
                                    }
                                    order.push(Ordering { expr, descending });
                                    if !self.symbol(',') {
                                        break;
                                    }
                                }
                            }
                            self.require_symbol(')')?;
                            Expr::ArrayAgg(Box::new(value), order)
                        } else if matches!(path.as_slice(), [name] if name == "trim")
                            && self.word("both")
                        {
                            let characters = self.expr()?;
                            self.require_word("from")?;
                            let input = self.expr()?;
                            self.require_symbol(')')?;
                            Expr::Call(
                                vec!["pg_catalog".into(), "btrim".into()],
                                vec![input, characters],
                            )
                        } else {
                            let mut args = Vec::new();
                            if !self.symbol(')') {
                                loop {
                                    args.push(self.expr()?);
                                    if !self.symbol(',') {
                                        break;
                                    }
                                }
                                self.require_symbol(')')?;
                            }
                            Expr::Call(path, args)
                        }
                    } else {
                        Expr::Column(path)
                    }
                }
                Some(Token::Parameter(index)) => {
                    self.pos += 1;
                    Expr::Parameter(index)
                }
                Some(Token::Symbol('*')) => {
                    return Err(unsupported("wildcard catalog projections are unsupported"));
                }
                _ => return Err(syntax("expected expression")),
            }
        };
        let mut casts = 0;
        loop {
            if self.symbol('.') {
                self.predicate_budget()?;
                expr = Expr::RecordField(Box::new(expr), self.identifier()?);
                continue;
            }
            if self.symbol('[') {
                self.predicate_budget()?;
                let index = self.expr()?;
                self.require_symbol(']')?;
                expr = Expr::Subscript(Box::new(expr), Box::new(index));
                continue;
            }
            if self.peek() != Some(&Token::Cast) {
                break;
            }
            casts += 1;
            self.casts += 1;
            if casts > 64 || self.casts > 128 {
                return Err(unsupported("too many catalog casts"));
            }
            self.pos += 1;
            let quoted = matches!(self.peek(), Some(Token::Quoted(_)));
            let mut target = self.identifier()?;
            if target == "pg_catalog" && self.symbol('.') {
                target = self.identifier()?;
            }
            let target = match target.as_str() {
                "char" if quoted => CastType::InternalChar,
                "char" => CastType::Char,
                "boolean" | "bool" => CastType::Boolean,
                "bigint" => CastType::Bigint,
                "varchar" => CastType::Varchar,
                "text" => CastType::Text,
                "name" => CastType::Name,
                "oid" => CastType::Oid,
                "xid" => CastType::Xid,
                "regclass" => CastType::Regclass,
                "regproc" => CastType::Regproc,
                // Keep the supported name conversion atomic: a standalone
                // reg* result would require a separate catalog wire type.
                "regtype" | "regnamespace" | "regoperator" | "regprocedure" | "regoper" => {
                    if self.peek() != Some(&Token::Cast) {
                        return Err(unsupported(
                            "catalog object names require a varchar conversion",
                        ));
                    }
                    self.pos += 1;
                    let mut conversion = self.identifier()?;
                    if conversion == "pg_catalog" && self.symbol('.') {
                        conversion = self.identifier()?;
                    }
                    if !matches!(conversion.as_str(), "varchar" | "text") {
                        return Err(unsupported("unsupported catalog object name conversion"));
                    }
                    self.casts += 1;
                    if self.casts > 128 {
                        return Err(unsupported("too many catalog casts"));
                    }
                    let object_name = match target.as_str() {
                        "regtype" => CastType::TypeName,
                        "regnamespace" => CastType::NamespaceName,
                        "regprocedure" => CastType::ProcedureName,
                        _ => CastType::OperatorName,
                    };
                    // Keep the required final conversion in the AST: varchar
                    // and text have distinct scalar and array wire identities.
                    expr = Expr::Cast(Box::new(expr), object_name);
                    if conversion == "varchar" {
                        CastType::Varchar
                    } else {
                        CastType::Text
                    }
                }
                "smallint" | "int2" => {
                    if self.symbol('[') {
                        self.require_symbol(']')?;
                        CastType::Int2Array
                    } else {
                        CastType::Smallint
                    }
                }
                "int" | "integer" | "int4" => {
                    if self.symbol('[') {
                        self.require_symbol(']')?;
                        CastType::IntArray
                    } else {
                        CastType::Integer
                    }
                }
                _ => return Err(unsupported("unsupported catalog cast")),
            };
            expr = Expr::Cast(Box::new(expr), target);
        }
        Ok(expr)
    }
    fn relation(&mut self, derived: &mut Vec<Cte>) -> ParseResult<Relation> {
        if self.symbol('(') {
            if self.next_cte >= 16 {
                return Err(unsupported(
                    "catalog queries support at most sixteen materializations",
                ));
            }
            let id = self.next_cte;
            self.next_cte += 1;
            let previous = std::mem::replace(&mut self.constant_select, true);
            let query = self.query();
            self.constant_select = previous;
            let query = query?;
            self.require_symbol(')')?;
            self.word("as");
            let alias = self.identifier()?;
            if query.from.name == scalar_relation().name
                && (!query.ctes.is_empty()
                    || !query.joins.is_empty()
                    || query.filter.is_some()
                    || query
                        .projections
                        .iter()
                        .any(|p| !matches!(p.expr, Expr::Integer(_)))
                    || query.unions.iter().any(|(all, arm)| {
                        !all || arm.from.name != scalar_relation().name
                            || !arm.joins.is_empty()
                            || arm.filter.is_some()
                            || arm
                                .projections
                                .iter()
                                .any(|p| !matches!(p.expr, Expr::Integer(_)))
                    }))
            {
                return Err(unsupported(
                    "constant catalog derived relations require integer SELECTs",
                ));
            }
            derived.push(Cte {
                id,
                derived: true,
                query,
            });
            return Ok(Relation {
                name: alias.clone(),
                alias,
                function: None,
                cte_id: Some(id),
            });
        }
        let path = self.path()?;
        if self.symbol('(') {
            if !matches!(
                path.last().map(String::as_str),
                Some("unnest" | "generate_series" | "pg_indexam_has_property")
            ) || (path.len() != 1 && !(path.len() == 2 && path[0] == "pg_catalog"))
            {
                return Err(unsupported("unsupported catalog table function"));
            }
            let mut args = vec![self.expr()?];
            while self.symbol(',') {
                args.push(self.expr()?);
            }
            self.require_symbol(')')?;
            let ordinality = self.word("with");
            if ordinality {
                self.require_word("ordinality")?;
            }
            let name = path.last().unwrap().clone();
            let alias = if self.word("as") || self.is_alias() {
                self.identifier()?
            } else {
                name.clone()
            };
            let mut columns = if name == "unnest" {
                vec![name.clone()]
            } else {
                vec![alias.clone()]
            };
            if ordinality {
                columns.push("ordinality".into());
            }
            if self.symbol('(') {
                let mut aliases = vec![self.identifier()?];
                while self.symbol(',') {
                    aliases.push(self.identifier()?);
                }
                self.require_symbol(')')?;
                if aliases.len() > columns.len() {
                    return Err(syntax("too many table function column aliases"));
                }
                for (column, alias) in columns.iter_mut().zip(aliases) {
                    *column = alias;
                }
            }
            return Ok(Relation {
                function: Some(TableFunction {
                    expr: Expr::Call(path, args),
                    columns,
                    ordinality,
                }),
                cte_id: None,
                name,
                alias,
            });
        }
        let name = match path.as_slice() {
            [name] => name.clone(),
            [catalog, name] if catalog == "pg_catalog" => name.clone(),
            [schema, name]
                if schema == "information_schema"
                    && matches!(
                        name.as_str(),
                        "schemata"
                            | "tables"
                            | "views"
                            | "columns"
                            | "table_constraints"
                            | "key_column_usage"
                            | "referential_constraints"
                            | "constraint_column_usage"
                    ) =>
            {
                format!("information_schema.{name}")
            }
            _ => return Err(unsupported("unsupported catalog relation qualification")),
        };
        let cte_id = if path.len() == 1 {
            self.cte_scope
                .iter()
                .rev()
                .find(|(n, _)| n == &name)
                .map(|(_, id)| *id)
        } else {
            None
        };
        if cte_id.is_none() && path.len() == 1 && self.shadowed.contains(&name) {
            return Err(unsupported(
                "mixed public and catalog relations are unsupported",
            ));
        }
        let standard = matches!(path.as_slice(), [schema, relation] if schema == "information_schema" && matches!(relation.as_str(), "schemata" | "tables" | "views" | "columns" | "table_constraints" | "key_column_usage" | "referential_constraints" | "constraint_column_usage"));
        if cte_id.is_none() && !is_catalog_relation(&name) && !standard {
            return Err((
                "42P01",
                format!("relation pg_catalog.{name} does not exist"),
            ));
        }
        let alias = if self.word("as") || self.is_alias() {
            self.identifier()?
        } else if standard {
            path.last().unwrap().clone()
        } else {
            name.clone()
        };
        Ok(Relation {
            function: None,
            name,
            alias,
            cte_id,
        })
    }
    fn is_alias(&self) -> bool {
        match self.peek() {
            Some(Token::Quoted(_)) => true,
            Some(Token::Word(s)) => !matches!(
                s.as_str(),
                "from"
                    | "natural"
                    | "left"
                    | "join"
                    | "on"
                    | "using"
                    | "where"
                    | "order"
                    | "limit"
                    | "group"
                    | "having"
                    | "union"
                    | "offset"
                    | "inner"
                    | "right"
                    | "full"
                    | "cross"
                    | "asc"
                    | "desc"
                    | "end"
                    | "then"
                    | "else"
            ),
            _ => false,
        }
    }
    // Query nesting and total definitions are bounded independently of scalar depth.
    // Unique IDs keep a nested name shadow distinct from its outer materialization.
    fn query(&mut self) -> ParseResult<Select> {
        if self.query_depth >= 8 {
            return Err(unsupported("catalog query nesting exceeds eight levels"));
        }
        self.query_depth += 1;
        let scope = self.cte_scope.len();
        let result = self.query_inner();
        self.cte_scope.truncate(scope);
        self.query_depth -= 1;
        result
    }
    fn query_inner(&mut self) -> ParseResult<Select> {
        let mut ctes = Vec::new();
        let mut names = std::collections::HashSet::new();
        if self.word("with") {
            if self.word("recursive") {
                return Err(unsupported("recursive catalog CTEs are unsupported"));
            }
            loop {
                let name = self.identifier()?;
                if !names.insert(name.clone()) {
                    return Err(("42712", "duplicate catalog CTE name".into()));
                }
                if self.next_cte >= 16 {
                    return Err(unsupported("catalog queries support at most sixteen CTEs"));
                }
                let id = self.next_cte;
                self.next_cte += 1;
                let mut columns = Vec::new();
                if self.symbol('(') {
                    loop {
                        columns.push(self.identifier()?);
                        if !self.symbol(',') {
                            break;
                        }
                    }
                    self.require_symbol(')')?;
                }
                self.require_word("as")?;
                self.require_symbol('(')?;
                if !matches!(self.peek(), Some(Token::Word(w)) if w == "select" || w == "with") {
                    return Err(unsupported("only read-only catalog CTEs are supported"));
                }
                // Nonrecursive definitions see earlier CTEs and outer scopes only.
                let mut query = self.query()?;
                self.require_symbol(')')?;
                if columns.len() > query.projections.len() {
                    return Err(syntax("too many CTE column aliases"));
                }
                for (projection, alias) in query.projections.iter_mut().zip(columns) {
                    projection.name = alias;
                }
                self.cte_scope.push((name, id));
                ctes.push(Cte {
                    id,
                    derived: false,
                    query,
                });
                if !self.symbol(',') {
                    break;
                }
            }
        }
        if !matches!(self.peek(), Some(Token::Word(w)) if w == "select") {
            return Err(unsupported("only read-only catalog SELECT is supported"));
        }
        let mut select = self.select()?;
        while self.word("union") {
            if select.unions.len() >= 16 {
                return Err(unsupported(
                    "catalog queries support at most sixteen UNION arms",
                ));
            }
            let all = self.word("all");
            if !all {
                self.word("distinct");
            }
            if !select.order.is_empty() || select.limit.is_some() {
                return Err(syntax("ORDER BY/LIMIT must follow the UNION"));
            }
            let mut arm = if self.word("values") {
                self.require_symbol('(')?;
                let mut values = Vec::new();
                loop {
                    let expr = self.expr()?;
                    if !constant(&expr) {
                        return Err(unsupported("catalog VALUES requires constant input"));
                    }
                    values.push(Projection {
                        expr,
                        name: format!("column{}", values.len() + 1),
                    });
                    if !self.symbol(',') {
                        break;
                    }
                }
                self.require_symbol(')')?;
                Select {
                    ctes: Vec::new(),
                    distinct: false,
                    unions: Vec::new(),
                    projections: values,
                    from: scalar_relation(),
                    joins: Vec::new(),
                    filter: None,
                    order: Vec::new(),
                    limit: None,
                }
            } else {
                self.select()?
            };
            select.order = std::mem::take(&mut arm.order);
            select.limit = arm.limit.take();
            select.unions.push((all, arm));
        }
        ctes.append(&mut select.ctes);
        select.ctes = ctes;
        Ok(select)
    }
    fn select(&mut self) -> ParseResult<Select> {
        self.require_word("select")?;
        let distinct = self.word("distinct");
        let projection_start = self.pos;
        let mut projections = Vec::new();
        loop {
            if self.peek() == Some(&Token::Word("from".into())) {
                return Err(syntax("expected expression"));
            }
            let expr = if self.symbol('*') {
                Expr::Column(vec!["*".into()])
            } else if matches!(self.peek(), Some(Token::Word(name)) if name == "row_number")
                && self.tokens.get(self.pos + 1) == Some(&Token::Symbol('('))
            {
                self.pos += 2;
                self.require_symbol(')')?;
                self.require_word("over")?;
                self.require_symbol('(')?;
                self.require_word("partition")?;
                self.require_word("by")?;
                let partition = self.path()?;
                self.require_word("order")?;
                self.require_word("by")?;
                let order = self.path()?;
                let descending = self.word("desc");
                if !descending {
                    self.word("asc");
                }
                self.require_symbol(')')?;
                Expr::RowNumber {
                    partition,
                    order,
                    descending,
                }
            } else {
                self.expr()?
            };
            let name = if self.word("as") || self.is_alias() {
                self.identifier()?
            } else {
                label(&expr)
            };
            projections.push(Projection { expr, name });
            if !self.symbol(',') {
                break;
            }
        }
        let mut ctes = Vec::new();
        let from = if self.word("from") {
            self.relation(&mut ctes)?
        } else {
            if !(self.constant_select && projections.iter().all(|p| matches!(p.expr, Expr::Integer(_)))) && !identity_scalar(&self.tokens[projection_start..self.pos]) && !oid_scalar(&self.tokens[projection_start..self.pos]) && !self.tokens[projection_start..self.pos].windows(2).any(|w| matches!(&w[0], Token::Word(s) if matches!(s.as_str(), "pg_get_serial_sequence" | "to_regclass" | "pg_get_expr" | "pg_get_viewdef")) && w[1] == Token::Symbol('(')) && !self.tokens[projection_start..self.pos].windows(4).any(|w| {
                matches!(&w[0],Token::Word(s) if s=="pg_catalog") && w[1]==Token::Symbol('.')
                && matches!(&w[2],Token::Word(s) if matches!(s.as_str(),"age" | "pg_is_in_recovery" | "txid_current" | "format_type" | "pg_get_indexdef" | "pg_get_constraintdef" | "pg_partition_ancestors"))
                && w[3]==Token::Symbol('(')
            }) { return Err(unsupported("catalog scalar SELECT requires a native PG probe")); }
            scalar_relation()
        };
        let mut joins = Vec::new();
        loop {
            let natural = self.word("natural");
            let comma = self.symbol(',');
            let cross = comma || self.word("cross");
            let left = if comma {
                false
            } else if cross {
                self.require_word("join")?;
                false
            } else if self.word("left") {
                self.word("outer");
                self.require_word("join")?;
                true
            } else if self.word("inner") {
                self.require_word("join")?;
                false
            } else if self.word("join") {
                false
            } else {
                break;
            };
            if joins.len() >= 8 {
                return Err(unsupported("catalog queries support at most eight joins"));
            }
            let relation = self.relation(&mut ctes)?;
            let mut using = Vec::new();
            let on = if natural || cross {
                Expr::Boolean(true)
            } else if self.word("using") {
                self.require_symbol('(')?;
                loop {
                    self.predicate_budget()?;
                    let name = self.identifier()?;
                    if using.contains(&name) {
                        return Err(("42701", "duplicate JOIN USING column".into()));
                    }
                    using.push(name);
                    if !self.symbol(',') {
                        break;
                    }
                }
                self.require_symbol(')')?;
                Expr::Boolean(true)
            } else {
                self.require_word("on")?;
                self.expr()?
            };
            joins.push(Join {
                left,
                natural,
                using,
                relation,
                on,
            });
        }
        let filter = if self.word("where") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut order = Vec::new();
        if self.word("order") {
            self.require_word("by")?;
            loop {
                let expr = self.expr()?;
                let descending = self.word("desc");
                if !descending {
                    self.word("asc");
                }
                order.push(Ordering { expr, descending });
                if !self.symbol(',') {
                    break;
                }
            }
        }
        let limit = if self.word("limit") {
            match self.peek().cloned() {
                Some(Token::Number(n)) => {
                    self.pos += 1;
                    let n = n.parse::<i64>().map_err(|_| syntax("invalid LIMIT"))?;
                    Some(usize::try_from(n).map_err(|_| syntax("invalid LIMIT"))?)
                }
                _ => return Err(syntax("expected nonnegative LIMIT")),
            }
        } else {
            None
        };
        Ok(Select {
            ctes,
            distinct,
            unions: Vec::new(),
            projections,
            from,
            joins,
            filter,
            order,
            limit,
        })
    }
}
fn scalar_relation() -> Relation {
    Relation {
        function: None,
        cte_id: None,
        name: "__pg_scalar".into(),
        alias: "__pg_scalar".into(),
    }
}

fn label(expr: &Expr) -> String {
    match expr {
        Expr::Column(path) | Expr::Call(path, _) => path.last().unwrap().clone(),
        Expr::CountRows => "count".into(),
        Expr::RowNumber { .. } => "row_number".into(),
        Expr::RecordField(_, field) => field.clone(),
        Expr::Cast(expr, _) | Expr::Subscript(expr, _) => label(expr),
        Expr::ScalarSubquery(query) if query.projections.len() == 1 => {
            query.projections[0].name.clone()
        }
        Expr::Case { no, .. } => {
            let name = label(no);
            if name == "?column?" {
                "case".into()
            } else {
                name
            }
        }
        _ => "?column?".into(),
    }
}

/// A tokenized relation reference, not catalog text inside strings/comments,
/// determines ownership. Ordinary engine SQL is untouched.
pub(crate) fn parse(sql: &str) -> ParseResult<Option<Select>> {
    parse_shadowed(sql, &[])
}

pub(crate) fn is_catalog_relation(name: &str) -> bool {
    matches!(
        name,
        "pg_user" | "pg_roles" | "pg_shadow" | "pg_auth_members"
    ) || name == "pg_opclass"
        || name == "pg_locks"
        || crate::pg_oid::SYSTEM_RELATIONS
            .iter()
            .any(|(n, _)| *n == name)
}

// Track FROM lists at each nesting level so a mixed comma join cannot fall
// through to the native engine. Projection commas are not relation separators.
fn implicit_positions(tokens: &[Token]) -> Vec<(usize, String)> {
    let mut from = vec![false];
    let mut found = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let relation = match token {
            Token::Word(w) if matches!(w.as_str(), "from" | "join") => {
                *from.last_mut().unwrap() = true;
                true
            }
            Token::Word(w)
                if matches!(
                    w.as_str(),
                    "where" | "on" | "group" | "having" | "order" | "limit" | "union"
                ) =>
            {
                *from.last_mut().unwrap() = false;
                false
            }
            Token::Symbol(',') => *from.last().unwrap(),
            Token::Symbol('(') => {
                from.push(false);
                false
            }
            Token::Symbol(')') => {
                if from.len() > 1 {
                    from.pop();
                }
                false
            }
            _ => false,
        };
        if relation && tokens.get(i + 2) != Some(&Token::Symbol('.')) {
            if let Some(Token::Word(name) | Token::Quoted(name)) = tokens.get(i + 1) {
                found.push((i + 1, name.clone()));
            }
        }
    }
    found
}

// Exclude lexical CTE references from the ownership probe. Definitions see
// earlier siblings and outer scopes; a nonrecursive CTE cannot hide its own
// physical source. Walk token ranges iteratively, including nested subqueries,
// without imposing the catalog evaluator's grammar on ordinary engine SQL.
fn cte_reference_positions(tokens: &[Token]) -> std::collections::HashSet<usize> {
    let mut closes = vec![None; tokens.len()];
    let mut opens = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        match token {
            Token::Symbol('(') => opens.push(i),
            Token::Symbol(')') => {
                if let Some(open) = opens.pop() {
                    closes[open] = Some(i);
                }
            }
            _ => {}
        }
    }
    let word = |i: usize, name: &str| matches!(tokens.get(i), Some(Token::Word(w)) if w == name);
    let name = |i: usize| match tokens.get(i) {
        Some(Token::Word(w) | Token::Quoted(w)) => Some(w.clone()),
        _ => None,
    };
    let positions: std::collections::HashMap<_, _> =
        implicit_positions(tokens).into_iter().collect();
    let mut hidden = std::collections::HashSet::new();
    let mut ranges = vec![(0, tokens.len(), Vec::<String>::new())];
    while let Some((mut i, end, mut scope)) = ranges.pop() {
        if word(i, "with") {
            i += 1;
            let recursive = word(i, "recursive");
            i += usize::from(recursive);
            loop {
                let Some(cte) = name(i) else { break };
                i += 1;
                if tokens.get(i) == Some(&Token::Symbol('(')) {
                    let Some(close) = closes[i] else { break };
                    i = close + 1;
                }
                if !word(i, "as") {
                    break;
                }
                i += 1;
                if word(i, "not") {
                    i += 1;
                }
                if word(i, "materialized") {
                    i += 1;
                }
                if tokens.get(i) != Some(&Token::Symbol('(')) {
                    break;
                }
                let Some(close) = closes[i] else { break };
                let mut body_scope = scope.clone();
                if recursive {
                    body_scope.push(cte.clone());
                }
                ranges.push((i + 1, close, body_scope));
                scope.push(cte);
                i = close + 1;
                if tokens.get(i) != Some(&Token::Symbol(',')) {
                    break;
                }
                i += 1;
            }
        }
        while i < end {
            if tokens[i] == Token::Symbol('(') {
                if let Some(close) = closes[i] {
                    ranges.push((i + 1, close, scope.clone()));
                    i = close + 1;
                    continue;
                }
            }
            if positions.get(&i).is_some_and(|name| scope.contains(name)) {
                hidden.insert(i);
            }
            i += 1;
        }
    }
    hidden
}

pub(crate) fn implicit_relations(sql: &str) -> Vec<String> {
    lex(sql)
        .map(|tokens| {
            let ctes = cte_reference_positions(&tokens);
            implicit_positions(&tokens)
                .into_iter()
                .filter(|(position, name)| !ctes.contains(position) && is_catalog_relation(name))
                .map(|(_, n)| n)
                .collect()
        })
        .unwrap_or_default()
}

// Candidate user relations need shared binding before the catalog parser can
// distinguish an unsupported mixed query from an unresolved CTE reference.
pub(crate) fn ordinary_relations(sql: &str) -> Vec<String> {
    lex(sql)
        .map(|tokens| {
            let ctes = cte_reference_positions(&tokens);
            implicit_positions(&tokens)
                .into_iter()
                .filter(|(position, name)| !ctes.contains(position) && !is_catalog_relation(name))
                .map(|(_, name)| name)
                .collect()
        })
        .unwrap_or_default()
}

// Standalone identity expressions read shared actors at Execute time.
// Queries with native relations retain their existing executor ownership.
fn identity_scalar(tokens: &[Token]) -> bool {
    !tokens.iter().any(|t| matches!(t, Token::Word(s) if s == "from" || s == "join"))
        && tokens.iter().any(|t| matches!(t, Token::Word(s) if matches!(s.as_str(), "pg_table_is_visible" | "pg_type_is_visible" | "pg_function_is_visible" | "session_user" | "current_user" | "current_role" | "pg_has_role" | "pg_get_userbyid" | "has_database_privilege" | "has_schema_privilege" | "has_function_privilege" | "has_type_privilege" | "has_sequence_privilege" | "has_table_privilege" | "has_column_privilege" | "has_any_column_privilege")))
}

// Standalone OID constants use the checked catalog codec.
fn oid_scalar(tokens: &[Token]) -> bool {
    !tokens
        .iter()
        .any(|t| matches!(t, Token::Word(s) if s == "from" || s == "join"))
        && tokens.windows(2).any(|w| {
            w[0] == Token::Cast
                && matches!(&w[1], Token::Word(s) if matches!(s.as_str(), "oid" | "regclass"))
        })
}

pub(crate) fn parse_shadowed(sql: &str, shadowed: &[String]) -> ParseResult<Option<Select>> {
    let tokens = match lex_with_catalog_escapes(sql, true) {
        Ok(tokens) => tokens,
        Err(error) => {
            // Preserve engine ownership for lexical errors outside catalog SQL.
            if sql.to_ascii_lowercase().contains("pg_catalog.") {
                return Err(error);
            }
            return Ok(None);
        }
    };
    // Determine ownership without rewriting tokens: lexical CTE scope must
    // take precedence over a same-named public relation during parsing.
    let standard = tokens.windows(4).any(|w| {
        matches!(&w[0], Token::Word(s) if matches!(s.as_str(), "from" | "join"))
            && matches!(&w[1], Token::Word(s) | Token::Quoted(s) if s == "information_schema")
            && w[2] == Token::Symbol('.')
            && matches!(&w[3], Token::Word(s) | Token::Quoted(s) if matches!(s.as_str(), "schemata" | "tables" | "views" | "columns" | "table_constraints" | "key_column_usage" | "referential_constraints" | "constraint_column_usage"))
    });
    let catalog = standard || tokens.windows(4).enumerate().any(|(index, w)| {
        matches!(&w[0], Token::Word(s) if matches!(s.as_str(), "from" | "join"))
            && matches!(&w[1], Token::Word(s) | Token::Quoted(s) if s == "pg_catalog")
            && w[2] == Token::Symbol('.')
            // This ordinary SRF belongs to the shared execution engine. Real
            // catalog relations in the same query still retain ownership.
            && !(matches!(&w[3], Token::Word(s) | Token::Quoted(s) if matches!(s.as_str(), "generate_series" | "unnest"))
                && tokens.get(index + 4) == Some(&Token::Symbol('(')))
    }) || tokens.windows(3).any(|w| {
        matches!(&w[0], Token::Word(s) | Token::Quoted(s) if s == "pg_catalog")
            && w[1] == Token::Symbol('.')
            && matches!(&w[2], Token::Word(s) | Token::Quoted(s) if is_catalog_relation(s))
    });
    let scalar_catalog = tokens.windows(2).any(|w| matches!(&w[0], Token::Word(s) if matches!(s.as_str(), "pg_get_serial_sequence" | "to_regclass" | "pg_get_expr" | "pg_get_viewdef")) && w[1] == Token::Symbol('(')) || tokens.windows(4).any(|w| {
        matches!(&w[0], Token::Word(s) if s=="pg_catalog") && w[1]==Token::Symbol('.')
        && matches!(&w[2], Token::Word(s) if matches!(s.as_str(), "age" | "pg_is_in_recovery" | "txid_current" | "format_type" | "pg_get_indexdef" | "pg_get_constraintdef" | "pg_partition_ancestors"))
        && w[3]==Token::Symbol('(')
    });
    let ctes = cte_reference_positions(&tokens);
    let implicit_catalog = implicit_positions(&tokens).iter().any(|(position, name)| {
        is_catalog_relation(name) && !ctes.contains(position) && !shadowed.contains(name)
    });
    if !catalog
        && !implicit_catalog
        && !scalar_catalog
        && !oid_scalar(&tokens)
        && !identity_scalar(&tokens)
    {
        return Ok(None);
    }
    if !matches!(tokens.first(), Some(Token::Word(s)) if s == "select" || s == "with") {
        return Err(unsupported("only catalog SELECT is supported"));
    }
    let mut parser = Parser {
        tokens,
        pos: 0,
        depth: 0,
        casts: 0,
        predicates: 0,
        query_depth: 0,
        next_cte: 0,
        constant_select: false,
        cte_scope: Vec::new(),
        shadowed: shadowed.to_vec(),
    };
    let query = parser.query()?;
    parser.symbol(';');
    if parser.peek().is_some() {
        return Err(unsupported(
            "unsupported catalog clause or multiple statements",
        ));
    }
    Ok(Some(query))
}

fn constant(expr: &Expr) -> bool {
    match expr {
        Expr::Null | Expr::Integer(_) | Expr::Text(_) | Expr::Boolean(_) | Expr::Parameter(_) => {
            true
        }
        Expr::Cast(inner, _) => constant(inner),
        _ => false,
    }
}
