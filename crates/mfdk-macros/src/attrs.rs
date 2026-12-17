//! Reading `#[mfdk(..)]` and doc attributes, and the checks a derive makes
//! on what it reads.

use mfdk_describe::declare::{self, FlowId, Rational};
use mfdk_describe::{codec, vocab};
use syn::ext::IdentExt;
use syn::meta::ParseNestedMeta;
use syn::spanned::Spanned;
use syn::{Attribute, Error, Expr, ExprArray, Ident, Lit, LitInt, LitStr, Result, Type, UnOp};

/// What a field's `#[mfdk(..)]` attributes say.
#[derive(Default)]
pub struct FieldAttrs {
    pub default: Option<Expr>,
    pub change: Option<Ident>,
    pub range: Option<(i64, i64)>,
    pub max_len: Option<u32>,
    pub view_skip: bool,
    pub one_of: Option<Vec<LitStr>>,
    pub provisional: Option<Ident>,
}

/// Reads a field's attributes, refusing a key outside `allowed`.
pub fn field_attrs(attrs: &[Attribute], allowed: &[&str]) -> Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    each(attrs, allowed, |key, meta| {
        match key {
            "default" => out.default = Some(meta.value()?.parse()?),
            "change" => out.change = Some(one_of(meta, &["roll", "key", "breaking"])?),
            "range" => out.range = Some(range(&meta.value()?.parse()?)?),
            "max_len" => {
                let lit: LitInt = meta.value()?.parse()?;
                match lit.base10_parse::<u32>() {
                    Ok(n) if n > 0 => out.max_len = Some(n),
                    _ => {
                        return Err(Error::new(
                            lit.span(),
                            "`max_len` is an integer from 1 to 2^32 - 1",
                        ));
                    }
                }
            }
            "view" => {
                one_of(meta, &["skip"])?;
                out.view_skip = true;
            }
            "one_of" => out.one_of = Some(strings(meta)?),
            "provisional" => out.provisional = meta.path.get_ident().cloned(),
            _ => unreachable!("keys are checked against `allowed`"),
        }
        Ok(())
    })?;
    Ok(out)
}

/// Calls `f` with each key of every `#[mfdk(..)]` attribute, refusing a
/// key outside `allowed` or given twice.
pub fn each(
    attrs: &[Attribute],
    allowed: &[&str],
    mut f: impl FnMut(&str, &ParseNestedMeta) -> Result<()>,
) -> Result<()> {
    let mut seen = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident("mfdk")) {
        attr.parse_nested_meta(|meta| {
            let key = meta
                .path
                .get_ident()
                .map(|i| i.to_string())
                .unwrap_or_default();
            if !allowed.contains(&key.as_str()) {
                let expected = allowed.join("`, `");
                return Err(meta.error(format!("unknown key; expected one of `{expected}`")));
            }
            if seen.contains(&key) {
                return Err(meta.error(format!("`{key}` given twice")));
            }
            seen.push(key.clone());
            f(&key, &meta)
        })?;
    }
    Ok(())
}

/// A value `key = word` where the word is one of `words`.
pub fn one_of(meta: &ParseNestedMeta, words: &[&str]) -> Result<Ident> {
    let word: Ident = meta.value()?.parse()?;
    if !words.contains(&word.to_string().as_str()) {
        let expected = words.join("`, `");
        return Err(Error::new(
            word.span(),
            format!("expected one of `{expected}`"),
        ));
    }
    Ok(word)
}

/// `lo..=hi` of integer literals, `lo` at most `hi`.
fn range(expr: &Expr) -> Result<(i64, i64)> {
    let refuse = || Error::new(expr.span(), "`range` is `lo..=hi` of integer literals");
    let Expr::Range(r) = expr else {
        return Err(refuse());
    };
    let (Some(lo), Some(hi), syn::RangeLimits::Closed(_)) = (&r.start, &r.end, r.limits) else {
        return Err(refuse());
    };
    let bound = |e: &Expr| integer(e).and_then(|v| i64::try_from(v).ok());
    let (lo, hi) = (bound(lo).ok_or_else(refuse)?, bound(hi).ok_or_else(refuse)?);
    if lo > hi {
        return Err(Error::new(expr.span(), "`range` is empty"));
    }
    Ok((lo, hi))
}

/// The value of an integer literal, negated or not.
fn integer(expr: &Expr) -> Option<i128> {
    match peel_expr(expr) {
        Expr::Lit(lit) => match &lit.lit {
            Lit::Int(i) => i.base10_parse().ok(),
            _ => None,
        },
        Expr::Unary(u) if matches!(u.op, UnOp::Neg(_)) => integer(&u.expr)?.checked_neg(),
        _ => None,
    }
}

/// The values of an integer type whose path ends in its primitive name.
pub fn primitive_bounds(ty: &Type) -> Option<(i128, i128)> {
    Some(match last_name(ty)?.as_str() {
        "u8" => (0, u8::MAX.into()),
        "u16" => (0, u16::MAX.into()),
        "u32" => (0, u32::MAX.into()),
        "u64" => (0, MAX_SAFE),
        "i8" => (i8::MIN.into(), i8::MAX.into()),
        "i16" => (i16::MIN.into(), i16::MAX.into()),
        "i32" => (i32::MIN.into(), i32::MAX.into()),
        "i64" => (-MAX_SAFE, MAX_SAFE),
        _ => return None,
    })
}

/// The largest integer the vocabulary holds, `2^53 - 1`.
const MAX_SAFE: i128 = (1 << 53) - 1;

/// Refuses floats, hashed collections and an option of an option anywhere
/// in a field's type, a String or Vec of the field itself, through an
/// Option, without `max_len`, a `range` outside the integer type or, for a
/// type of another name, beyond 2^53 - 1 in magnitude, and a literal
/// default the declaration cannot hold.
pub fn check_type(ty: &Type, attrs: &FieldAttrs) -> Result<()> {
    walk(ty)?;
    if attrs.max_len.is_none()
        && let Some(name) = last_name(unwrap_options(ty)).filter(|n| *n == "String" || *n == "Vec")
    {
        return Err(Error::new(
            ty.span(),
            format!("a {name} needs `#[mfdk(max_len = N)]`"),
        ));
    }
    let (min, max) = primitive_bounds(unwrap_options(ty)).unwrap_or((-MAX_SAFE, MAX_SAFE));
    if let Some((lo, hi)) = attrs.range
        && (i128::from(lo) < min || i128::from(hi) > max)
    {
        return Err(Error::new(
            ty.span(),
            format!("`range` reaches outside {min}..={max}"),
        ));
    }
    check_default(ty, attrs)?;
    check_one_of(ty, attrs)
}

/// Refuses an allowed set on a type other than `Rational`, an empty one, a
/// value a `Rational` cannot read, a repeated value, and a literal default
/// outside the set.
fn check_one_of(ty: &Type, attrs: &FieldAttrs) -> Result<()> {
    let Some(values) = &attrs.one_of else {
        return Ok(());
    };
    if last_name(ty).as_deref() != Some("Rational") {
        return Err(Error::new(ty.span(), "`one_of` is a Rational parameter's"));
    }
    let Some(first) = values.first() else {
        return Err(Error::new(ty.span(), "`one_of` names at least one rate"));
    };
    let mut seen = Vec::new();
    for v in values {
        let text = v.value();
        if !rational(&text) {
            return Err(Error::new(v.span(), "a rate is `\"n/d\"`, d at least 1"));
        }
        if seen.contains(&text) {
            return Err(Error::new(v.span(), format!("`{text}` is given twice")));
        }
        seen.push(text);
    }
    if let Some(Expr::Lit(syn::ExprLit {
        lit: Lit::Str(default),
        ..
    })) = attrs.default.as_ref().map(peel_expr)
        && !seen.contains(&default.value())
    {
        return Err(Error::new(
            first.span(),
            format!("`one_of` holds the default `{}`", default.value()),
        ));
    }
    Ok(())
}

/// Refuses a literal default outside the field's range or integer type, or
/// beyond 2^53 - 1 in magnitude, a string default longer than `max_len`,
/// and text a `Rational` or an id cannot read. A default written as another
/// expression, and text for a type of another name, is not checked here.
fn check_default(ty: &Type, attrs: &FieldAttrs) -> Result<()> {
    let Some(expr) = &attrs.default else {
        return Ok(());
    };
    let refuse = |message: String| Err(Error::new(expr.span(), message));
    let name = last_name(ty);
    if let Some(v) = integer(expr) {
        let (lo, hi) = attrs
            .range
            .map(|(lo, hi)| (i128::from(lo), i128::from(hi)))
            .or_else(|| primitive_bounds(ty))
            .or_else(|| (name.as_deref() == Some("Idx")).then_some((0, MAX_SAFE)))
            .unwrap_or((-MAX_SAFE, MAX_SAFE));
        if !(lo..=hi).contains(&v) {
            return refuse(format!("the default {v} lies outside {lo}..={hi}"));
        }
    }
    let Expr::Lit(syn::ExprLit {
        lit: Lit::Str(text),
        ..
    }) = peel_expr(expr)
    else {
        return Ok(());
    };
    let text = text.value();
    match name.as_deref() {
        Some("String")
            if attrs
                .max_len
                .is_some_and(|n| text.chars().count() > n as usize) =>
        {
            refuse("the default is longer than `max_len`".to_owned())
        }
        Some("Rational") if !rational(&text) => refuse(
            "a Rational default is `\"n/d\"`, integers below 2^53 in magnitude, d at least 1"
                .to_owned(),
        ),
        Some("FlowId" | "SourceId") if text.parse::<FlowId>().is_err() => {
            refuse(format!("`{text}` is not an IS-04 resource id"))
        }
        _ => Ok(()),
    }
}

/// Whether `text` is a default a `Rational` field holds, by the rule the
/// codec applies.
fn rational(text: &str) -> bool {
    codec::encode(
        &vocab::Type::Rational,
        &declare::default_value::<Rational, _>(text),
    )
    .is_ok()
}

fn walk(ty: &Type) -> Result<()> {
    if option_inner(ty).and_then(option_inner).is_some() {
        return Err(Error::new(
            ty.span(),
            "an option of an option is not in the MFDK vocabulary",
        ));
    }
    match ty {
        Type::Path(p) => {
            for segment in &p.path.segments {
                let message = match segment.ident.to_string().as_str() {
                    "f32" | "f64" => Some("floats are not in the MFDK vocabulary"),
                    "HashMap" => Some("a HashMap has no order; use a BTreeMap"),
                    "HashSet" => Some("a HashSet has no order; use a BTreeSet"),
                    _ => None,
                };
                if let Some(message) = message {
                    return Err(Error::new(segment.ident.span(), message));
                }
                if let syn::PathArguments::AngleBracketed(args) = &segment.arguments {
                    for arg in &args.args {
                        if let syn::GenericArgument::Type(t) = arg {
                            walk(t)?;
                        }
                    }
                }
            }
            Ok(())
        }
        Type::Paren(t) => walk(&t.elem),
        Type::Group(t) => walk(&t.elem),
        _ => Ok(()),
    }
}

/// The `T` of `Option<T>`.
pub fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(p) = peel(ty) else { return None };
    let last = p.path.segments.last()?;
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    match args.args.first()? {
        syn::GenericArgument::Type(inner) if last.ident == "Option" => Some(inner),
        _ => None,
    }
}

/// A type with every `Option` around it taken off.
fn unwrap_options(mut ty: &Type) -> &Type {
    while let Some(inner) = option_inner(ty) {
        ty = inner;
    }
    ty
}

/// The name of a type's last path segment.
fn last_name(ty: &Type) -> Option<String> {
    let Type::Path(p) = peel(ty) else { return None };
    Some(p.path.segments.last()?.ident.to_string())
}

/// A type without the parentheses around it and the invisible group a
/// `macro_rules!` `$t:ty` puts around it.
fn peel(mut ty: &Type) -> &Type {
    while let Type::Paren(syn::TypeParen { elem, .. }) | Type::Group(syn::TypeGroup { elem, .. }) =
        ty
    {
        ty = elem;
    }
    ty
}

/// An expression without the parentheses around it and the invisible group
/// a `macro_rules!` `$d:expr` puts around it.
fn peel_expr(mut expr: &Expr) -> &Expr {
    while let Expr::Paren(syn::ExprParen { expr: inner, .. })
    | Expr::Group(syn::ExprGroup { expr: inner, .. }) = expr
    {
        expr = inner;
    }
    expr
}

/// The doc comment, one line per `///` line, without the space after the
/// slashes; `None` when there is none.
pub fn doc(attrs: &[Attribute]) -> Option<String> {
    let lines: Vec<String> = attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .filter_map(|a| match &a.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                Expr::Lit(syn::ExprLit {
                    lit: Lit::Str(s), ..
                }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        })
        .map(|line| {
            line.strip_prefix(' ')
                .unwrap_or(&line)
                .trim_end()
                .to_owned()
        })
        .collect();
    let text = lines.join("\n").trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// The wire name of a field: its identifier without `r#`.
pub fn wire(ident: &Ident) -> String {
    ident.unraw().to_string()
}

/// `TimeOfDay` as `time_of_day`: lower case, with an underscore before
/// every upper-case letter but the first.
pub fn snake_case(ident: &Ident) -> String {
    let mut out = String::new();
    for (i, c) in ident.unraw().to_string().chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// `late_by` as `LateBy`: the Rust variant a lower-case word names.
pub fn snake_to_camel(s: &str) -> String {
    s.split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |c| {
                c.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}

/// The elements of `[a, b]`.
pub fn array(meta: &ParseNestedMeta) -> Result<Vec<Expr>> {
    let array: ExprArray = meta.value()?.parse()?;
    Ok(array.elems.into_iter().collect())
}

/// The string literals of `["a", "b"]`.
pub fn strings(meta: &ParseNestedMeta) -> Result<Vec<LitStr>> {
    array(meta)?
        .into_iter()
        .map(|e| match e {
            Expr::Lit(syn::ExprLit {
                lit: Lit::Str(s), ..
            }) => Ok(s),
            other => Err(Error::new(other.span(), "expected a string literal")),
        })
        .collect()
}

/// Whether `s` is a JSON Pointer (RFC 6901) with no `{..}` placeholder
/// token.
pub fn literal_pointer(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    let Some(rest) = s.strip_prefix('/') else {
        return false;
    };
    rest.split('/').all(|token| {
        let escapes_ok = token
            .match_indices('~')
            .all(|(i, _)| matches!(token.as_bytes().get(i + 1), Some(b'0' | b'1')));
        let placeholder = token.starts_with('{') && token.ends_with('}');
        escapes_ok && !placeholder
    })
}

/// Whether `s` names a command: lower-case letters, digits and
/// underscores, starting with a letter.
pub fn command_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Whether `s` is a DNS label (RFC 1123), as a chart and its Kubernetes
/// objects are named: at most 63 lower-case letters, digits and hyphens,
/// starting with a letter and ending with a letter or digit.
pub fn function_name(s: &str) -> bool {
    s.len() <= 63
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use proc_macro2::Span;

    #[test]
    fn snake_case_splits_before_each_capital() {
        for (rust, wire) in [
            ("SetGain", "set_gain"),
            ("TimeOfDay", "time_of_day"),
            ("TBar", "t_bar"),
            ("Cut", "cut"),
        ] {
            assert_eq!(snake_case(&Ident::new(rust, Span::call_site())), wire);
        }
    }

    #[test]
    fn pointers_are_literal_rfc_6901() {
        for ok in ["", "/gain", "/a~1b/c~0", "/strips/0"] {
            assert!(literal_pointer(ok), "{ok}");
        }
        for bad in ["gain", "/a~2", "/a~", "/gain/{ch}"] {
            assert!(!literal_pointer(bad), "{bad}");
        }
    }

    #[test]
    fn names_follow_their_rules() {
        assert!(command_name("set_gain") && command_name("tbar2"));
        assert!(!command_name("SetGain") && !command_name("_x") && !command_name("a-b"));
        assert!(function_name("mxl-gain") && function_name("tcgen"));
        assert!(!function_name("Gain") && !function_name("gain-") && !function_name("1gain"));
        assert!(!function_name(&"a".repeat(64)));
    }
}
