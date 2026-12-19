//! The handle: a class readiness expression evaluated over one object, as
//! the platform evaluates it. The object's fields are bound as dynamic
//! values, so `int()` on one of its strings has no overload, while
//! `string()` makes it a typed string that `int()` takes.
//!
//! The subset is what readiness expressions use: integer and string
//! literals without escapes, field selection, map and list indexing,
//! `has()`, `int()`, `string()`, `!`, `&&`, `||`, comparisons and `?:`.
//! Anything else is an error, never a value.

use std::fmt;

use serde_json::Value;

/// Why an expression has no value. The platform reads it as not ready.
#[derive(Debug, Clone, PartialEq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn error<T>(msg: impl Into<String>) -> Result<T, Error> {
    Err(Error(msg.into()))
}

/// Evaluates `expr` over `object`, whose top-level fields are its
/// variables, to the boolean a readiness expression yields.
pub fn ready(expr: &str, object: &Value) -> Result<bool, Error> {
    let mut parser = Parser {
        tokens: tokens(expr)?,
        at: 0,
    };
    let ast = parser.cond()?;
    if let Some(t) = parser.tokens.get(parser.at) {
        return error(format!("unexpected {t:?}"));
    }
    match eval(&ast, object)? {
        V::Bool(b) | V::Dyn(Value::Bool(b)) => Ok(b),
        other => error(format!("the expression yields {other:?}, not a bool")),
    }
}

/// A value: a typed result, or a part of the object, which is dynamic.
#[derive(Debug, Clone, PartialEq)]
enum V {
    Bool(bool),
    Int(i64),
    Str(String),
    Dyn(Value),
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Int(i64),
    Str(String),
    Ident(String),
    Punct(&'static str),
}

const PUNCT: [&str; 17] = [
    "&&", "||", "==", "!=", ">=", "<=", ">", "<", "!", "?", ":", "(", ")", "[", "]", ".", ",",
];

fn tokens(src: &str) -> Result<Vec<Tok>, Error> {
    let mut out = Vec::new();
    let mut rest = src.trim_start();
    while !rest.is_empty() {
        let c = rest.chars().next().expect("not empty");
        if c == '\'' || c == '"' {
            let Some(end) = rest[1..].find(c) else {
                return error("an unterminated string");
            };
            if rest[1..=end].contains('\\') {
                return error("a string with an escape");
            }
            out.push(Tok::Str(rest[1..=end].to_owned()));
            rest = &rest[end + 2..];
        } else if c.is_ascii_digit() {
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let n = rest[..end]
                .parse()
                .map_err(|_| Error(format!("{} is out of range", &rest[..end])))?;
            out.push(Tok::Int(n));
            rest = &rest[end..];
        } else if c.is_ascii_alphabetic() || c == '_' {
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            out.push(Tok::Ident(rest[..end].to_owned()));
            rest = &rest[end..];
        } else if let Some(p) = PUNCT.iter().find(|p| rest.starts_with(**p)) {
            out.push(Tok::Punct(p));
            rest = &rest[p.len()..];
        } else {
            return error(format!("unexpected {c:?}"));
        }
        rest = rest.trim_start();
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    And,
    Or,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Lit(V),
    Ident(String),
    Select(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Has(Box<Expr>, String),
    Call(String, Box<Expr>),
    Not(Box<Expr>),
    Binary(Op, Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
}

struct Parser {
    tokens: Vec<Tok>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.at)
    }

    fn eat(&mut self, p: &str) -> bool {
        let hit = matches!(self.peek(), Some(Tok::Punct(q)) if *q == p);
        self.at += usize::from(hit);
        hit
    }

    fn expect(&mut self, p: &str) -> Result<(), Error> {
        if self.eat(p) {
            Ok(())
        } else {
            error(format!("expected {p:?}, found {:?}", self.peek()))
        }
    }

    fn cond(&mut self) -> Result<Expr, Error> {
        let test = self.binary(0)?;
        if !self.eat("?") {
            return Ok(test);
        }
        let then = self.cond()?;
        self.expect(":")?;
        let other = self.cond()?;
        Ok(Expr::Cond(Box::new(test), Box::new(then), Box::new(other)))
    }

    /// Binary operators by CEL's precedence: `||`, then `&&`, then the
    /// comparisons, which do not chain.
    fn binary(&mut self, level: u8) -> Result<Expr, Error> {
        if level == 2 {
            let lhs = self.unary()?;
            let op = [
                ("==", Op::Eq),
                ("!=", Op::Ne),
                (">=", Op::Ge),
                ("<=", Op::Le),
                (">", Op::Gt),
                ("<", Op::Lt),
            ]
            .into_iter()
            .find(|(p, _)| self.eat(p));
            return match op {
                Some((_, op)) => Ok(Expr::Binary(op, Box::new(lhs), Box::new(self.unary()?))),
                None => Ok(lhs),
            };
        }
        let (p, op) = if level == 0 {
            ("||", Op::Or)
        } else {
            ("&&", Op::And)
        };
        let mut lhs = self.binary(level + 1)?;
        while self.eat(p) {
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(self.binary(level + 1)?));
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Expr, Error> {
        if self.eat("!") {
            return Ok(Expr::Not(Box::new(self.unary()?)));
        }
        let mut e = self.primary()?;
        loop {
            if self.eat(".") {
                let Some(Tok::Ident(f)) = self.peek().cloned() else {
                    return error(format!("expected a field, found {:?}", self.peek()));
                };
                self.at += 1;
                e = Expr::Select(Box::new(e), f);
            } else if self.eat("[") {
                let key = self.cond()?;
                self.expect("]")?;
                e = Expr::Index(Box::new(e), Box::new(key));
            } else {
                return Ok(e);
            }
        }
    }

    fn primary(&mut self) -> Result<Expr, Error> {
        let t = self.peek().cloned();
        self.at += 1;
        match t {
            Some(Tok::Int(n)) => Ok(Expr::Lit(V::Int(n))),
            Some(Tok::Str(s)) => Ok(Expr::Lit(V::Str(s))),
            Some(Tok::Punct("(")) => {
                let e = self.cond()?;
                self.expect(")")?;
                Ok(e)
            }
            Some(Tok::Ident(name)) if self.eat("(") => {
                let arg = self.cond()?;
                self.expect(")")?;
                match (name.as_str(), arg) {
                    ("has", Expr::Select(e, f)) => Ok(Expr::Has(e, f)),
                    ("has", _) => error("invalid argument to has() macro"),
                    ("int" | "string", arg) => Ok(Expr::Call(name, Box::new(arg))),
                    _ => error(format!("undeclared reference to '{name}'")),
                }
            }
            Some(Tok::Ident(name)) => Ok(match name.as_str() {
                "true" => Expr::Lit(V::Bool(true)),
                "false" => Expr::Lit(V::Bool(false)),
                _ => Expr::Ident(name),
            }),
            other => error(format!("unexpected {other:?}")),
        }
    }
}

fn eval(e: &Expr, object: &Value) -> Result<V, Error> {
    Ok(match e {
        Expr::Lit(v) => v.clone(),
        Expr::Ident(name) => match object.get(name) {
            Some(v) => V::Dyn(v.clone()),
            None => return error(format!("undeclared reference to '{name}'")),
        },
        Expr::Select(e, f) => match eval(e, object)? {
            V::Dyn(Value::Object(m)) => match m.get(f) {
                Some(v) => V::Dyn(v.clone()),
                None => return error(format!("no such key: {f}")),
            },
            other => return error(format!("{other:?} has no field {f}")),
        },
        Expr::Index(e, key) => match (eval(e, object)?, eval(key, object)?) {
            (V::Dyn(Value::Object(m)), V::Str(k) | V::Dyn(Value::String(k))) => match m.get(&k) {
                Some(v) => V::Dyn(v.clone()),
                None => return error(format!("no such key: {k}")),
            },
            (V::Dyn(Value::Array(a)), key) => {
                let v = int(&key).and_then(|i| usize::try_from(i).ok().and_then(|i| a.get(i)));
                match v {
                    Some(v) => V::Dyn(v.clone()),
                    None => return error(format!("index {key:?} out of range")),
                }
            }
            (e, key) => return error(format!("no such overload: {e:?}[{key:?}]")),
        },
        Expr::Has(e, f) => match eval(e, object)? {
            V::Dyn(Value::Object(m)) => V::Bool(m.contains_key(f)),
            other => return error(format!("{other:?} has no field {f}")),
        },
        Expr::Call(name, arg) => {
            let v = eval(arg, object)?;
            match (name.as_str(), v) {
                ("int", V::Int(n)) => V::Int(n),
                ("int", V::Str(s)) => match s.parse() {
                    Ok(n) => V::Int(n),
                    Err(_) => return error(format!("cannot convert {s:?} to int")),
                },
                ("int", V::Dyn(Value::Number(n))) if n.is_i64() => V::Int(n.as_i64().unwrap()),
                ("string", V::Str(s) | V::Dyn(Value::String(s))) => V::Str(s),
                ("string", V::Int(n)) => V::Str(n.to_string()),
                (name, V::Dyn(Value::String(_))) => {
                    return error(format!("no such overload: {name}(string)"));
                }
                (name, v) => return error(format!("no such overload: {name}({v:?})")),
            }
        }
        Expr::Not(e) => V::Bool(!truth(eval(e, object)?)?),
        // Commutative as in CEL: a side that decides the result wins over
        // an error on the other.
        Expr::Binary(op @ (Op::And | Op::Or), a, b) => {
            let decides = *op == Op::Or;
            let (a, b) = (
                eval(a, object).and_then(truth),
                eval(b, object).and_then(truth),
            );
            match (a, b) {
                (Ok(x), _) | (_, Ok(x)) if x == decides => V::Bool(decides),
                (Err(e), _) | (_, Err(e)) => return Err(e),
                _ => V::Bool(!decides),
            }
        }
        Expr::Binary(op, a, b) => {
            let (a, b) = (eval(a, object)?, eval(b, object)?);
            let order = match (int(&a), int(&b), text(&a), text(&b)) {
                (Some(x), Some(y), _, _) => x.cmp(&y),
                (_, _, Some(x), Some(y)) => x.cmp(y),
                _ => return error(format!("no such overload: {a:?} {op:?} {b:?}")),
            };
            V::Bool(match op {
                Op::Eq => order.is_eq(),
                Op::Ne => order.is_ne(),
                Op::Lt => order.is_lt(),
                Op::Le => order.is_le(),
                Op::Gt => order.is_gt(),
                Op::Ge => order.is_ge(),
                Op::And | Op::Or => unreachable!("handled above"),
            })
        }
        Expr::Cond(test, then, other) => {
            if truth(eval(test, object)?)? {
                eval(then, object)?
            } else {
                eval(other, object)?
            }
        }
    })
}

fn truth(v: V) -> Result<bool, Error> {
    match v {
        V::Bool(b) | V::Dyn(Value::Bool(b)) => Ok(b),
        other => error(format!("{other:?} is not a bool")),
    }
}

fn int(v: &V) -> Option<i64> {
    match v {
        V::Int(n) => Some(*n),
        V::Dyn(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

fn text(v: &V) -> Option<&str> {
    match v {
        V::Str(s) => Some(s),
        V::Dyn(Value::String(s)) => Some(s),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const MIN: &str = "mfdk.qvest-digital.com/ready-min";

    fn set(ready: Option<i64>, min: &str) -> Value {
        let mut status = json!({"replicas": 3});
        if let Some(n) = ready {
            status["readyReplicas"] = json!(n);
        }
        json!({"metadata": {"annotations": {MIN: min}}, "status": status})
    }

    // The platform binds the object as a dynamic value: `int()` on its
    // annotation, a string, has no overload there, which reads every
    // release as not ready, while `int(string(..))` and `int()` on a
    // literal pass.
    #[test]
    fn int_refuses_a_dynamic_string_and_takes_a_typed_one() {
        let o = set(Some(1), "1");
        assert_eq!(ready("int(\"1\") == 1", &o), Ok(true));
        let dynamic = format!("int(metadata.annotations['{MIN}']) == 1");
        let refused = ready(&dynamic, &o).unwrap_err();
        assert_eq!(refused.0, "no such overload: int(string)");
        let typed = format!("int(string(metadata.annotations['{MIN}'])) == 1");
        assert_eq!(ready(&typed, &o), Ok(true));
    }

    #[test]
    fn the_charts_expression_counts_ready_pods_against_the_annotation() {
        let r = |n, min| ready(mfdk_chart::READY, &set(n, min));
        assert_eq!(r(Some(3), "2"), Ok(true));
        assert_eq!(r(Some(2), "2"), Ok(true));
        assert_eq!(r(Some(1), "2"), Ok(false));
        assert_eq!(r(None, "1"), Ok(false));
        assert_eq!(r(None, "0"), Ok(true));
        let bare = json!({"metadata": {"annotations": {}}, "status": {}});
        let missing = ready(mfdk_chart::READY, &bare).unwrap_err();
        assert_eq!(missing.0, format!("no such key: {MIN}"));
    }

    #[test]
    fn operators_bind_by_precedence() {
        let o = json!({"a": 1, "b": "x", "l": [5, 6]});
        assert_eq!(ready("a == 1 || a == 2 && b == 'y'", &o), Ok(true));
        assert_eq!(ready("!(a == 1) ? false : l[1] > 5", &o), Ok(true));
        assert_eq!(
            ready("has(a.b)", &o).unwrap_err().0,
            "Dyn(Number(1)) has no field b"
        );
        assert_eq!(
            ready("a == 'x'", &o).unwrap_err().0.split(':').next(),
            Some("no such overload")
        );
        assert!(ready("a >=", &o).is_err());
        assert!(ready("a == 1 )", &o).is_err());
        assert_eq!(
            ready("a", &o).unwrap_err().0,
            "the expression yields Dyn(Number(1)), not a bool"
        );
    }

    // An error on one side of && or || yields to a side that decides.
    #[test]
    fn and_and_or_absorb_an_error_the_other_side_decides() {
        let o = json!({"a": 1});
        assert_eq!(ready("a.x == 1 || a == 1", &o), Ok(true));
        assert_eq!(ready("a == 2 && a.x == 1", &o), Ok(false));
        assert!(ready("a.x == 1 && a == 1", &o).is_err());
        assert!(ready("a.x == 1 || a == 2", &o).is_err());
    }

    // Every construct outside the subset is refused, so the evaluator
    // never yields a value the platform would not.
    #[test]
    fn a_construct_outside_the_subset_is_an_error() {
        let o = json!({"a": 1, "s": "x", "l": [1, 2], "m": {"k": 1}});
        for expr in [
            "a + 1 == 2",
            "-1 < a",
            "1.5 < 2",
            "1u == 1",
            "0x1 == 1",
            "[1][0] == 1",
            "{'k': 1}.k == 1",
            "'k' in m",
            "size(l) == 2",
            "l.exists(x, x > 1)",
            "s.startsWith('x')",
            r"'a\n' == s",
            "r'x' == s",
            "b'x' == s",
            "a == null",
            "int(a, a) == 1",
            "1 < 2 < 3",
            "true == true",
            "string(true) == 'true'",
            "a ? true : false",
            "m['k'] == 'k'",
            "l[2] == 1",
            "duration('1s') == duration('1s')",
        ] {
            assert!(ready(expr, &o).is_err(), "{expr} evaluated");
        }
    }
}
