//! The compute crate's lints beyond clippy.
//!
//! | id | what fails |
//! |---|---|
//! | MFDK-LNT-001 | a call in `compute/clippy.toml`: a clock, randomness, I/O, a thread, an unordered container, a std transcendental, run-time CPU-feature dispatch, an approximate reciprocal |
//! | MFDK-LNT-002 | a blocking, locking or formatting call on an RT path (`mfdk-rt`'s `clippy.toml`) |
//! | MFDK-LNT-003 | [`float_math`]: a release binary's graph whose float math is not the pinned software libm |
//! | MFDK-LNT-004 | [`describe`]: a `describe` that branches on target or feature |
//!
//! The first two are clippy deny lists, each with a probe crate that
//! uses every entry once; `.github/scripts/lint_probes.py` checks that
//! clippy still flags each.

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::visit::{self, Visit};
use syn::{Attribute, ImplItem, Item, ItemImpl, Macro};

/// One lint failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub id: &'static str,
    pub message: String,
}

/// MFDK-LNT-003 over the release binary's resolved graph, as `cargo tree
/// -e normal,no-proc-macro --prefix none --format '{p}|{f}'` prints it
/// for the function's package and target: a `libm` without
/// `force-soft-floats` takes the arch's instructions for some functions,
/// and `num-traits` with `std` routes its `Float` methods to std's, which
/// call the system libm. Either makes content differ between nodes.
/// Dev-dependencies, build scripts and proc macros are not in the binary,
/// and their features, which `cargo metadata` would add, do not count.
/// `mfdk check` prunes `mfdk`, whose runtime takes num-traits with std;
/// a crate the function reaches still prints the features the build
/// unifies.
pub fn float_math(tree: &str) -> Vec<Finding> {
    let mut found = Vec::new();
    for line in tree.lines() {
        let Some((package, features)) = line.split_once('|') else {
            continue;
        };
        let mut words = package.split_whitespace();
        let (Some(name), Some(version)) = (words.next(), words.next()) else {
            continue;
        };
        let version = version.trim_start_matches('v');
        // A package printed before is marked (*).
        let features = features.trim_end().trim_end_matches("(*)").trim_end();
        let has = |f: &str| features.split(',').any(|x| x == f);
        let message = match name {
            "libm" if !has("force-soft-floats") => {
                format!("libm {version} lacks the force-soft-floats feature")
            }
            "num-traits" if has("std") => {
                format!("num-traits {version} has the std feature, which routes Float to std")
            }
            _ => continue,
        };
        let finding = Finding {
            id: "MFDK-LNT-003",
            message,
        };
        if !found.contains(&finding) {
            found.push(finding);
        }
    }
    found
}

/// MFDK-LNT-004 over one source file: a `describe` of an `impl
/// Component` holding `cfg!`, `#[cfg]` or `#[cfg_attr]`, a `cfg_if!` or
/// `cfg_select!`, or under a `cfg` of its function, its impl or a module
/// around it, declares differently per target or feature, so the
/// descriptor would depend on the build. A branch inside a function
/// `describe` calls is left to the descriptor test, which runs `describe`
/// twice.
pub fn describe(source: &str) -> syn::Result<Vec<Finding>> {
    let file = syn::parse_file(source)?;
    let mut found = Vec::new();
    components(&file.items, false, &mut found);
    Ok(found)
}

/// Checks the components among `items`, and in their modules; `under` is
/// whether a module around them carries a cfg.
fn components(items: &[Item], under: bool, found: &mut Vec<Finding>) {
    for item in items {
        match item {
            Item::Mod(m) => {
                if let Some((_, items)) = &m.content {
                    components(items, under || m.attrs.iter().any(is_cfg), found);
                }
            }
            Item::Impl(imp) => component(imp, under, found),
            _ => {}
        }
    }
}

fn component(imp: &ItemImpl, under: bool, found: &mut Vec<Finding>) {
    let Some((_, path, _)) = &imp.trait_ else {
        return;
    };
    if path.segments.last().is_none_or(|s| s.ident != "Component") {
        return;
    }
    for item in &imp.items {
        let ImplItem::Fn(f) = item else { continue };
        if f.sig.ident != "describe" {
            continue;
        }
        let mut cfg = Cfg(under);
        imp.attrs
            .iter()
            .chain(&f.attrs)
            .for_each(|a| cfg.visit_attribute(a));
        cfg.visit_block(&f.block);
        if cfg.0 {
            let ty = imp.self_ty.to_token_stream();
            found.push(Finding {
                id: "MFDK-LNT-004",
                message: format!("describe of {ty} branches on cfg"),
            });
        }
    }
}

fn is_cfg(a: &Attribute) -> bool {
    a.path().is_ident("cfg") || a.path().is_ident("cfg_attr")
}

/// Whether a `cfg` appears, as an attribute, a `cfg!` call or a macro that
/// branches on cfg, including inside other macros' arguments.
struct Cfg(bool);

/// Whether a macro's tokens hold `cfg!`, or `#[cfg]`, `#[cfg_attr]` or an
/// inner `#![...]` of either, at any depth.
fn has_cfg(tokens: TokenStream) -> bool {
    // The token before was `cfg`; the tokens before were `#` or `#!`.
    let (mut after_cfg, mut after_hash) = (false, false);
    for t in tokens {
        match &t {
            TokenTree::Punct(p) if after_cfg && p.as_char() == '!' => return true,
            TokenTree::Group(g)
                if after_hash
                    && g.delimiter() == Delimiter::Bracket
                    && matches!(g.stream().into_iter().next(),
                        Some(TokenTree::Ident(i)) if i == "cfg" || i == "cfg_attr") =>
            {
                return true;
            }
            TokenTree::Group(g) if has_cfg(g.stream()) => return true,
            _ => {}
        }
        after_hash = matches!(&t, TokenTree::Punct(p)
            if p.as_char() == '#' || after_hash && p.as_char() == '!');
        after_cfg = matches!(&t, TokenTree::Ident(i) if i == "cfg");
    }
    false
}

impl<'a> Visit<'a> for Cfg {
    fn visit_attribute(&mut self, a: &'a Attribute) {
        self.0 |= is_cfg(a);
    }

    fn visit_macro(&mut self, m: &'a Macro) {
        let named =
            m.path.segments.last().is_some_and(|s| {
                s.ident == "cfg" || s.ident == "cfg_if" || s.ident == "cfg_select"
            });
        self.0 |= named || has_cfg(m.tokens.clone());
        visit::visit_macro(self, m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A release graph as `cargo tree` prints it, with libm's and
    /// num-traits' features.
    fn tree(libm: &str, num_traits: &str) -> String {
        format!(
            "f v0.1.0 (/src/f)|\n\
             num-traits v0.2.19|{num_traits}\n\
             libm v0.2.15|{libm}\n\
             mfdk v0.1.0 (/src/mfdk)|\n\
             libm v0.2.15|{libm} (*)\n\
             pm v0.1.0 (proc-macro) (/src/pm)|\n\
             serde v1.0.0|derive,std\n"
        )
    }

    #[test]
    fn soft_float_libm_and_no_std_num_traits_pass() {
        assert_eq!(float_math(&tree("force-soft-floats", "libm")), []);
        assert_eq!(float_math(&tree("arch,force-soft-floats", "")), []);
    }

    // A libm without soft floats fails once, however often the graph
    // prints it.
    #[test]
    fn libm_without_soft_floats_fails() {
        let found = float_math(&tree("arch", "libm"));
        assert_eq!(
            found,
            [Finding {
                id: "MFDK-LNT-003",
                message: "libm 0.2.15 lacks the force-soft-floats feature".into(),
            }]
        );
    }

    #[test]
    fn num_traits_with_std_fails() {
        let found = float_math(&tree("force-soft-floats", "libm,std"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "MFDK-LNT-003");
        assert!(found[0].message.starts_with("num-traits 0.2.19"));
    }

    const CLEAN: &str = r#"
        impl mfdk::Component for Gen {
            fn describe(d: &mut mfdk::Describe) {
                d.output("out", 1);
            }
        }
        #[cfg(test)]
        mod tests {}
        impl Other for Gen {
            fn describe(d: &mut D) { if cfg!(unix) {} }
        }
    "#;

    #[test]
    fn a_describe_without_cfg_passes() {
        assert_eq!(describe(CLEAN).unwrap(), []);
    }

    // Each way a describe can depend on the build fails, wherever it sits.
    #[test]
    fn a_describe_with_cfg_fails() {
        for body in [
            "if cfg!(target_arch = \"x86_64\") { d.output(\"a\", 1); }",
            "#[cfg(feature = \"x\")] d.output(\"a\", 1);",
            "d.output(\"a\", if true { 1 } else { #[cfg_attr(unix, allow(x))] 2 });",
            "let v = vec![cfg!(unix)];",
            "d.output(\"a\", { let n = std::cfg!(unix); n as u32 });",
            "cfg_if::cfg_if! { if #[cfg(unix)] { d.output(\"a\", 1); } else { d.output(\"b\", 1); } }",
            "cfg_select! { unix => { d.output(\"a\", 1); } _ => { d.output(\"b\", 1); } }",
            "m! { #[cfg(unix)] d.output(\"a\", 1); }",
            "m! { #![cfg_attr(unix, x)] }",
        ] {
            let src =
                format!("impl Component for Gen {{ fn describe(d: &mut Describe) {{ {body} }} }}");
            let found = describe(&src).unwrap();
            assert_eq!(found.len(), 1, "{body}");
            assert_eq!(found[0].id, "MFDK-LNT-004");
            assert_eq!(found[0].message, "describe of Gen branches on cfg");
        }
        let src = "impl Component for Gen {\n #[cfg(unix)] fn describe(d: &mut Describe) {} }";
        assert_eq!(describe(src).unwrap().len(), 1);
    }

    // A component inside a module is checked, and a module's cfg puts
    // its describe under one.
    #[test]
    fn a_describe_in_a_module_is_checked() {
        let branching =
            "impl Component for Gen { fn describe(d: &mut Describe) { if cfg!(unix) {} } }";
        let plain = "impl Component for Gen { fn describe(d: &mut Describe) {} }";
        for (src, n) in [
            (format!("mod a {{ mod b {{ {branching} }} }}"), 1),
            (format!("#[cfg(unix)] mod a {{ {plain} }}"), 1),
            (format!("mod a {{ {plain} }}"), 0),
        ] {
            assert_eq!(describe(&src).unwrap().len(), n, "{src}");
        }
    }

    // A macro called with a cfg-like word, not an attribute or a call,
    // does not count.
    #[test]
    fn cfg_as_a_plain_token_passes() {
        let src = "impl Component for Gen { fn describe(d: &mut Describe) { m!(cfg); n![cfg]; } }";
        assert_eq!(describe(src).unwrap(), []);
    }
}
