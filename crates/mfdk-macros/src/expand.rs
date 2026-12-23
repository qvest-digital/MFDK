//! The code each derive and the function attribute emit.

use crate::attrs::{self, FieldAttrs};
use mfdk_describe::declare;
use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Error, Expr, Fields, Ident, LitInt, LitStr, Result, Type};

/// The path the emitted code names the MFDK by: the facade's hidden
/// re-export, so a function depends on `mfdk` alone.
fn krate() -> TokenStream {
    quote!(::mfdk::__private::mfdk_describe)
}

struct NamedField<'a> {
    ident: &'a Ident,
    ty: &'a Type,
    attrs: FieldAttrs,
    doc: Option<String>,
}

fn named_fields<'a>(
    fields: &'a Fields,
    allowed: &[&str],
    what: &str,
) -> Result<Vec<NamedField<'a>>> {
    let named = match fields {
        Fields::Named(named) => named.named.iter().collect(),
        Fields::Unit => Vec::new(),
        Fields::Unnamed(_) => {
            return Err(Error::new(
                fields.span(),
                format!("{what} has named fields only"),
            ));
        }
    };
    named
        .into_iter()
        .map(|f| {
            let attrs = attrs::field_attrs(&f.attrs, allowed)?;
            attrs::check_type(&f.ty, &attrs)?;
            Ok(NamedField {
                ident: f.ident.as_ref().expect("named"),
                ty: &f.ty,
                attrs,
                doc: attrs::doc(&f.attrs),
            })
        })
        .collect()
}

fn no_generics(input: &DeriveInput) -> Result<()> {
    if input.generics.params.is_empty() {
        Ok(())
    } else {
        Err(Error::new(
            input.generics.span(),
            "a declared type takes no generic parameters",
        ))
    }
}

/// The `Type` of a field, from the trait its attributes select.
fn field_type(f: &NamedField) -> Result<TokenStream> {
    let (k, ty) = (krate(), f.ty);
    Ok(match (f.attrs.max_len, f.attrs.range) {
        (Some(n), None) => {
            quote_spanned!(ty.span()=> <#ty as #k::declare::Bounded>::ty_bounded(#n))
        }
        (None, Some((lo, hi))) => {
            quote_spanned!(ty.span()=> <#ty as #k::declare::Ranged>::ty_in(#lo..=#hi))
        }
        (None, None) => quote_spanned!(ty.span()=> <#ty as #k::declare::Vocabulary>::ty()),
        (Some(_), Some(_)) => {
            return Err(Error::new(
                ty.span(),
                "`range` and `max_len` exclude each other",
            ));
        }
    })
}

/// A `Field` of the vocabulary, with `default` its default value's
/// expression.
fn field(f: &NamedField, default: Option<TokenStream>) -> Result<TokenStream> {
    let k = krate();
    let name = attrs::wire(f.ident);
    let ty = field_type(f)?;
    let default = default.map(|d| quote!(.with_default(#d)));
    let change = f.attrs.change.as_ref().map(|c| {
        let variant = Ident::new(&attrs::snake_to_camel(&c.to_string()), c.span());
        quote!(.with_change(#k::vocab::Change::#variant))
    });
    let doc = f.doc.as_ref().map(|d| quote!(.with_doc(#d)));
    let view = f.attrs.view_skip.then(|| quote!(.with_view_skip()));
    let provisional = f
        .attrs
        .provisional
        .as_ref()
        .map(|_| quote!(.with_provisional()));
    let rates = f.attrs.rates.as_ref().map(|values| {
        let ty = f.ty;
        quote!(.with_rates(::std::vec![#(#k::declare::default_value::<#ty, _>(#values)),*]))
    });
    Ok(quote!(#k::vocab::Field::new(#name, #ty) #default #change #doc #view #rates #provisional))
}

fn declared_default(f: &NamedField) -> Option<TokenStream> {
    let (k, ty) = (krate(), f.ty);
    f.attrs
        .default
        .as_ref()
        .map(|expr| quote_spanned!(expr.span()=> #k::declare::default_value::<#ty, _>(#expr)))
}

/// `AsValue` for a struct: an object of every field.
fn struct_values(name: &Ident, fields: &[NamedField]) -> TokenStream {
    let k = krate();
    let idents: Vec<_> = fields.iter().map(|f| f.ident).collect();
    let wires: Vec<_> = fields.iter().map(|f| attrs::wire(f.ident)).collect();
    let members = if fields.is_empty() {
        quote!(#k::declare::object(value)?;)
    } else {
        quote!(let members = #k::declare::object(value)?;)
    };
    quote! {
        #[automatically_derived]
        impl #k::declare::AsValue for #name {
            fn to_value(&self) -> #k::declare::serde_json::Value {
                #k::declare::serde_json::Value::Object(
                    ::core::iter::IntoIterator::into_iter([
                        #((
                            ::std::string::String::from(#wires),
                            #k::declare::AsValue::to_value(&self.#idents),
                        )),*
                    ])
                    .collect(),
                )
            }

            fn from_value(
                value: &#k::declare::serde_json::Value,
            ) -> ::core::result::Result<Self, #k::codec::Error> {
                #members
                ::core::result::Result::Ok(Self {
                    #(#idents: #k::declare::field(members, #wires)?,)*
                })
            }
        }
    }
}

/// `#[derive(Parameters)]`.
pub fn parameters(input: &DeriveInput) -> Result<TokenStream> {
    no_generics(input)?;
    attrs::each(&input.attrs, &[], |_, _| Ok(()))?;
    let Data::Struct(data) = &input.data else {
        return Err(Error::new(
            input.ident.span(),
            "Parameters derives on a struct",
        ));
    };
    let fields = named_fields(
        &data.fields,
        &[
            "default",
            "change",
            "range",
            "max_len",
            "rates",
            "provisional",
        ],
        "a parameter set",
    )?;
    let (k, name) = (krate(), &input.ident);
    let mut entries = Vec::new();
    let mut consts = Vec::new();
    for f in &fields {
        let wire = attrs::wire(f.ident);
        if wire == "redundancy" {
            return Err(Error::new(
                f.ident.span(),
                "the parameter `redundancy` is the MFDK's: it selects the redundancy mode the profile offers",
            ));
        }
        if wire == "timing" {
            return Err(Error::new(
                f.ident.span(),
                "the parameter `timing` is the MFDK's: it holds the booking's timing keys",
            ));
        }
        if wire == "metrics" {
            return Err(Error::new(
                f.ident.span(),
                "the parameter `metrics` is the MFDK's: it holds the instance's metrics keys",
            ));
        }
        let Some(default) = declared_default(f) else {
            return Err(Error::new(
                f.ident.span(),
                "a parameter needs `#[mfdk(default = ..)]`",
            ));
        };
        if f.attrs.change.is_none() {
            return Err(Error::new(
                f.ident.span(),
                "a parameter needs `#[mfdk(change = roll | key | breaking)]`",
            ));
        }
        if let Some(flag) = &f.attrs.provisional
            && f.attrs.change.as_ref().is_none_or(|c| c != "breaking")
        {
            return Err(Error::new(
                flag.span(),
                "`provisional` marks the default of a `breaking` parameter",
            ));
        }
        entries.push(field(f, Some(default))?);
        let (vis, ty) = (&data_vis(input, f), f.ty);
        let constant = format_ident!("{}", wire.to_uppercase(), span = f.ident.span());
        let doc = format!("The parameter `{wire}`.");
        consts.push(quote! {
            #[doc = #doc]
            #vis const #constant: #k::declare::Param<#ty> = #k::declare::Param::new(#wire);
        });
    }
    let values = struct_values(name, &fields);
    Ok(quote! {
        #values

        #[automatically_derived]
        impl #k::declare::Vocabulary for #name {
            fn ty() -> #k::vocab::Type {
                #k::vocab::Type::Struct { fields: ::std::vec![#(#entries),*] }
            }
        }

        #[automatically_derived]
        impl #k::declare::Parameters for #name {}

        #[allow(dead_code, reason = "a function need not use the Param const of every parameter")]
        impl #name {
            #(#consts)*
        }
    })
}

/// A field's visibility, as its const takes it.
fn data_vis(input: &DeriveInput, f: &NamedField) -> syn::Visibility {
    let Data::Struct(data) = &input.data else {
        unreachable!("a struct")
    };
    data.fields
        .iter()
        .find(|field| field.ident.as_ref() == Some(f.ident))
        .map(|field| field.vis.clone())
        .expect("the field is the struct's")
}

/// `#[derive(State)]`, on a struct or a fieldless enum.
pub fn state(input: &DeriveInput) -> Result<TokenStream> {
    no_generics(input)?;
    let mut version = None;
    attrs::each(&input.attrs, &["version"], |_, meta| {
        let lit: LitInt = meta.value()?.parse()?;
        version = Some(lit.base10_parse::<u32>()?);
        Ok(())
    })?;
    let (k, name) = (krate(), &input.ident);
    let version = match version {
        Some(v) => quote!(::core::option::Option::Some(#v)),
        None => quote!(::core::option::Option::None),
    };
    let body = match &input.data {
        Data::Struct(data) => state_struct(name, &data.fields)?,
        Data::Enum(data) => state_enum(name, data)?,
        Data::Union(_) => {
            return Err(Error::new(
                name.span(),
                "State derives on a struct or an enum",
            ));
        }
    };
    Ok(quote! {
        #body

        #[automatically_derived]
        impl #k::declare::State for #name {
            const VERSION: ::core::option::Option<u32> = #version;
        }
    })
}

fn state_struct(name: &Ident, fields: &Fields) -> Result<TokenStream> {
    let k = krate();
    let fields = named_fields(
        fields,
        &["default", "range", "max_len", "view"],
        "a state struct",
    )?;
    let mut entries = Vec::new();
    let mut inits = Vec::new();
    for f in &fields {
        let (ident, ty) = (f.ident, f.ty);
        if f.attrs.default.is_none()
            && let Some((lo, hi)) = f.attrs.range
            && attrs::option_inner(ty).is_none()
        {
            match attrs::primitive_bounds(ty) {
                Some(_) if (lo..=hi).contains(&0) => {}
                Some(_) => {
                    return Err(Error::new(
                        ident.span(),
                        "the field's default, 0, lies outside `range`; give it `#[mfdk(default = ..)]`",
                    ));
                }
                None => {
                    return Err(Error::new(
                        ty.span(),
                        "with `range`, a type not written as an integer or an `Option` needs `#[mfdk(default = ..)]`",
                    ));
                }
            }
        }
        let expect = format!(
            "the default of `{}` is a value of its type",
            attrs::wire(ident)
        );
        let init = match &f.attrs.default {
            Some(expr) => quote_spanned! {expr.span()=>
                <#ty as #k::declare::AsValue>::from_value(
                    &#k::declare::default_value::<#ty, _>(#expr),
                )
                .expect(#expect)
            },
            None => quote_spanned!(ty.span()=> <#ty as #k::declare::FieldDefault>::field_default()),
        };
        inits.push(quote!(#ident: #init));
        let default = quote!(#k::declare::AsValue::to_value(&defaults.#ident));
        entries.push(field(f, Some(default))?);
    }
    let defaults = (!fields.is_empty())
        .then(|| quote!(let defaults = <Self as ::core::default::Default>::default();));
    let values = struct_values(name, &fields);
    let type_name = attrs::wire(name);
    Ok(quote! {
        #values

        #[automatically_derived]
        impl ::core::default::Default for #name {
            fn default() -> Self {
                Self { #(#inits,)* }
            }
        }

        // Built once: its field defaults come from a `Default` state, which
        // can take long to construct, and every encode and decode reads it.
        #[automatically_derived]
        impl #k::declare::Vocabulary for #name {
            #[allow(
                clippy::disallowed_methods,
                reason = "encode and decode read it off RT, which the RT deny list allows"
            )]
            fn ty() -> #k::vocab::Type {
                static TY: ::std::sync::OnceLock<#k::vocab::Type> = ::std::sync::OnceLock::new();
                TY.get_or_init(|| {
                    #defaults
                    #k::vocab::Type::Named {
                        name: ::std::string::String::from(#type_name),
                        ty: ::std::boxed::Box::new(#k::vocab::Type::Struct {
                            fields: ::std::vec![#(#entries),*],
                        }),
                    }
                })
                .clone()
            }
        }
    })
}

fn state_enum(name: &Ident, data: &syn::DataEnum) -> Result<TokenStream> {
    let k = krate();
    if data.variants.is_empty() {
        return Err(Error::new(
            name.span(),
            "an enum of the vocabulary has a variant",
        ));
    }
    let mut variants = Vec::new();
    let mut wires = Vec::new();
    for v in &data.variants {
        if !matches!(v.fields, Fields::Unit) {
            return Err(Error::new(
                v.span(),
                "an enum of the vocabulary has fieldless variants only",
            ));
        }
        attrs::each(&v.attrs, &[], |_, _| Ok(()))?;
        variants.push(&v.ident);
        wires.push(attrs::snake_case(&v.ident));
    }
    Ok(quote! {
        #[automatically_derived]
        impl #k::declare::AsValue for #name {
            fn to_value(&self) -> #k::declare::serde_json::Value {
                #k::declare::serde_json::Value::from(#k::declare::MapKey::key(self))
            }

            fn from_value(
                value: &#k::declare::serde_json::Value,
            ) -> ::core::result::Result<Self, #k::codec::Error> {
                match #k::declare::string(value)? {
                    #(#wires => ::core::result::Result::Ok(Self::#variants),)*
                    _ => ::core::result::Result::Err(#k::declare::unknown_value()),
                }
            }
        }

        #[automatically_derived]
        impl #k::declare::Vocabulary for #name {
            fn ty() -> #k::vocab::Type {
                #k::vocab::Type::Enum {
                    values: ::std::vec![#(::std::string::String::from(#wires)),*],
                }
            }
        }

        #[automatically_derived]
        impl #k::declare::SetItem for #name {}

        #[automatically_derived]
        impl #k::declare::MapKey for #name {
            fn key(&self) -> ::std::string::String {
                ::std::string::String::from(match self {
                    #(Self::#variants => #wires,)*
                })
            }
        }
    })
}

/// What a command variant's attributes say.
#[derive(Default)]
struct CommandAttrs {
    name: Option<LitStr>,
    keys: Option<Vec<LitStr>>,
    affects: Option<Vec<Expr>>,
    effect: Option<Ident>,
    quantise: Option<Ident>,
    modes: Option<Vec<Ident>>,
    max_ahead_ms: Option<u64>,
    late: Option<Ident>,
    lock: Option<Ident>,
    role: Option<Ident>,
    ui: Option<Ui>,
}

#[derive(Default)]
struct Ui {
    label: Option<LitStr>,
    unit: Option<LitStr>,
    group: Option<LitStr>,
    order: Option<u32>,
    continuous: bool,
    max_rate_hz: Option<u32>,
}

fn command_attrs(variant: &syn::Variant) -> Result<CommandAttrs> {
    let mut out = CommandAttrs::default();
    let keys = [
        "name", "keys", "affects", "effect", "quantise", "timing", "lock", "role", "ui",
    ];
    attrs::each(&variant.attrs, &keys, |key, meta| {
        match key {
            "name" => {
                let name: LitStr = meta.value()?.parse()?;
                if !declare::command_name(&name.value()) {
                    return Err(Error::new(
                        name.span(),
                        "a command name is lower-case letters, digits and underscores, starting with a letter",
                    ));
                }
                out.name = Some(name);
            }
            "keys" => {
                let keys = attrs::strings(meta)?;
                for (i, key) in keys.iter().enumerate() {
                    if !declare::literal_pointer(&key.value()) {
                        return Err(Error::new(
                            key.span(),
                            "a key is a literal JSON Pointer (RFC 6901) into the state, without placeholders",
                        ));
                    }
                    if keys[..i].iter().any(|k| k.value() == key.value()) {
                        return Err(Error::new(key.span(), "key given twice"));
                    }
                }
                out.keys = Some(keys);
            }
            "affects" => {
                let outputs = attrs::array(meta)?;
                for (i, output) in outputs.iter().enumerate() {
                    let text = quote!(#output).to_string();
                    if outputs[..i].iter().any(|o| quote!(#o).to_string() == text) {
                        return Err(Error::new(output.span(), "output given twice"));
                    }
                }
                out.affects = Some(outputs);
            }
            "timing" => meta.parse_nested_meta(|inner| {
                let key = inner
                    .path
                    .get_ident()
                    .map(|i| i.to_string())
                    .unwrap_or_default();
                match key.as_str() {
                    "modes" => {
                        let mut modes: Vec<Ident> = Vec::new();
                        for e in attrs::array(&inner)? {
                            let Expr::Path(p) = &e else {
                                return Err(Error::new(e.span(), "expected a mode"));
                            };
                            let Some(mode) = p.path.get_ident() else {
                                return Err(Error::new(e.span(), "expected a mode"));
                            };
                            if !["immediate", "absolute", "relative"]
                                .contains(&mode.to_string().as_str())
                            {
                                return Err(Error::new(
                                    mode.span(),
                                    "expected one of `immediate`, `absolute`, `relative`",
                                ));
                            }
                            if modes.contains(mode) {
                                return Err(Error::new(mode.span(), "mode given twice"));
                            }
                            modes.push(mode.clone());
                        }
                        if modes.is_empty() {
                            return Err(inner.error("a command applies in at least one mode"));
                        }
                        out.modes = Some(modes);
                    }
                    "max_ahead_ms" => {
                        let lit: LitInt = inner.value()?.parse()?;
                        match lit.base10_parse::<u64>() {
                            Ok(ms) if (1..=declare::MAX_AHEAD_MS).contains(&ms) => {
                                out.max_ahead_ms = Some(ms)
                            }
                            _ => {
                                return Err(Error::new(
                                    lit.span(),
                                    "`max_ahead_ms` is at least 1 and at most 24 h, 86400000",
                                ));
                            }
                        }
                    }
                    "late" => out.late = Some(attrs::one_of(&inner, &["earliest", "reject"])?),
                    _ => {
                        return Err(inner.error(
                            "unknown key; expected one of `modes`, `max_ahead_ms`, `late`",
                        ));
                    }
                }
                Ok(())
            })?,
            "effect" => out.effect = Some(attrs::one_of(meta, &["set", "step"])?),
            "quantise" => out.quantise = Some(attrs::one_of(meta, &["tick"])?),
            "lock" => out.lock = Some(attrs::one_of(meta, &["none", "scheduled"])?),
            "role" => out.role = Some(attrs::one_of(meta, &["viewer", "operator", "admin"])?),
            "ui" => {
                let mut ui = Ui::default();
                meta.parse_nested_meta(|inner| {
                    let key = inner.path.get_ident().map(|i| i.to_string()).unwrap_or_default();
                    match key.as_str() {
                        "label" => ui.label = Some(inner.value()?.parse()?),
                        "unit" => ui.unit = Some(inner.value()?.parse()?),
                        "group" => ui.group = Some(inner.value()?.parse()?),
                        "order" => ui.order = Some(inner.value()?.parse::<LitInt>()?.base10_parse()?),
                        "continuous" => ui.continuous = true,
                        "max_rate_hz" => {
                            let lit: LitInt = inner.value()?.parse()?;
                            match lit.base10_parse::<u32>() {
                                Ok(hz) if hz > 0 => ui.max_rate_hz = Some(hz),
                                _ => return Err(Error::new(lit.span(), "`max_rate_hz` is at least 1")),
                            }
                        }
                        _ => {
                            return Err(inner.error(
                                "unknown key; expected one of `label`, `unit`, `group`, `order`, `continuous`, `max_rate_hz`",
                            ));
                        }
                    }
                    Ok(())
                })?;
                out.ui = Some(ui);
            }
            _ => unreachable!("keys are checked against the list"),
        }
        Ok(())
    })?;
    Ok(out)
}

/// `#[derive(Commands)]`.
pub fn commands(input: &DeriveInput) -> Result<TokenStream> {
    no_generics(input)?;
    attrs::each(&input.attrs, &[], |_, _| Ok(()))?;
    let Data::Enum(data) = &input.data else {
        return Err(Error::new(
            input.ident.span(),
            "Commands derives on an enum, one variant per command",
        ));
    };
    if data.variants.is_empty() {
        return Err(Error::new(
            input.ident.span(),
            "Commands derives on an enum with a variant; a function without commands \
             takes `type Command = mfdk::NoCommands;`",
        ));
    }
    let (k, name) = (krate(), &input.ident);
    let mut declarations = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    let (mut name_arms, mut args_arms, mut from_arms) = (Vec::new(), Vec::new(), Vec::new());
    for variant in &data.variants {
        let (a, wire) = command_name(variant, &mut names)?;
        let fields = named_fields(
            &variant.fields,
            &["default", "range", "max_len"],
            "a command",
        )?;
        let args = fields
            .iter()
            .map(|f| field(f, declared_default(f)))
            .collect::<Result<Vec<_>>>()?;
        let keys = match &a.keys {
            Some(keys) => keys.iter().map(LitStr::value).collect(),
            None => vec![format!("/{wire}")],
        };
        let affects = match &a.affects {
            Some(outputs) => quote!(::core::option::Option::Some(::std::vec![
                #(#k::declare::output_name(&#outputs)),*
            ])),
            None => quote!(::core::option::Option::None),
        };
        let timing = {
            let modes = a.modes.as_ref().map(|modes| {
                let modes = modes.iter().map(|m| {
                    let m = Ident::new(&attrs::snake_to_camel(&m.to_string()), m.span());
                    quote!(#k::declare::ApplyMode::#m)
                });
                quote!(modes: ::std::vec![#(#modes),*],)
            });
            let max_ahead = a.max_ahead_ms.map(|ms| quote!(max_ahead_ms: #ms,));
            let late = a.late.as_ref().map(|l| {
                let l = Ident::new(&attrs::snake_to_camel(&l.to_string()), l.span());
                quote!(late: #k::declare::Late::#l,)
            });
            let rest = (modes.is_none() || max_ahead.is_none() || late.is_none())
                .then(|| quote!(..::core::default::Default::default()));
            quote!(#k::declare::Timing { #modes #max_ahead #late #rest })
        };
        let word = |w: &Option<Ident>, ty: TokenStream| match w {
            Some(w) => {
                let w = Ident::new(&attrs::snake_to_camel(&w.to_string()), w.span());
                quote!(#ty::#w)
            }
            None => quote!(::core::default::Default::default()),
        };
        let effect = word(&a.effect, quote!(#k::declare::Effect));
        let quantise = word(&a.quantise, quote!(#k::declare::Quantise));
        let lock = word(&a.lock, quote!(#k::declare::Lock));
        let role = word(&a.role, quote!(#k::declare::Role));
        let ui = match &a.ui {
            Some(ui) => {
                let text = |s: &Option<LitStr>| match s {
                    Some(s) => {
                        quote!(::core::option::Option::Some(::std::string::String::from(#s)))
                    }
                    None => quote!(::core::option::Option::None),
                };
                let (label, unit, group) = (text(&ui.label), text(&ui.unit), text(&ui.group));
                let number = |n: Option<u32>| match n {
                    Some(n) => quote!(::core::option::Option::Some(#n)),
                    None => quote!(::core::option::Option::None),
                };
                let (order, rate, continuous) =
                    (number(ui.order), number(ui.max_rate_hz), ui.continuous);
                quote!(::core::option::Option::Some(#k::declare::Ui {
                    label: #label, unit: #unit, group: #group, order: #order,
                    continuous: #continuous, max_rate_hz: #rate,
                }))
            }
            None => quote!(::core::option::Option::None),
        };
        let doc = match attrs::doc(&variant.attrs) {
            Some(d) => quote!(::core::option::Option::Some(::std::string::String::from(#d))),
            None => quote!(::core::option::Option::None),
        };
        declarations.push(quote! {
            #k::declare::Command {
                name: ::std::string::String::from(#wire),
                args: ::std::vec![#(#args),*],
                keys: ::std::vec![#(::std::string::String::from(#keys)),*],
                affects: #affects,
                effect: #effect,
                quantise: #quantise,
                timing: #timing,
                lock: #lock,
                role: #role,
                ui: #ui,
                doc: #doc,
            }
        });

        let ident = &variant.ident;
        let idents: Vec<_> = fields.iter().map(|f| f.ident).collect();
        let wires: Vec<_> = fields.iter().map(|f| attrs::wire(f.ident)).collect();
        name_arms.push(quote!(Self::#ident { .. } => #wire,));
        args_arms.push(quote! {
            Self::#ident { #(#idents),* } => #k::declare::serde_json::Value::Object(
                ::core::iter::IntoIterator::into_iter([
                    #((::std::string::String::from(#wires), #k::declare::AsValue::to_value(#idents))),*
                ])
                .collect(),
            ),
        });
        let members = if fields.is_empty() {
            quote!(#k::declare::object(args)?;)
        } else {
            quote!(let members = #k::declare::object(args)?;)
        };
        from_arms.push(quote! {
            #wire => ::core::option::Option::Some((|| {
                #members
                ::core::result::Result::Ok(Self::#ident {
                    #(#idents: #k::declare::field(members, #wires)?,)*
                })
            })()),
        });
    }
    Ok(quote! {
        #[automatically_derived]
        impl #k::declare::Commands for #name {
            fn commands() -> ::std::vec::Vec<#k::declare::Command> {
                ::std::vec![#(#declarations),*]
            }

            fn name(&self) -> &'static str {
                match self {
                    #(#name_arms)*
                }
            }

            fn args(&self) -> #k::declare::serde_json::Value {
                match self {
                    #(#args_arms)*
                }
            }

            fn from_args(
                name: &str,
                args: &#k::declare::serde_json::Value,
            ) -> ::core::option::Option<::core::result::Result<Self, #k::codec::Error>> {
                match name {
                    #(#from_arms)*
                    _ => ::core::option::Option::None,
                }
            }
        }
    })
}

/// `#[derive(Snapshot)]`.
pub fn snapshot(input: &DeriveInput) -> Result<TokenStream> {
    no_generics(input)?;
    let name = &input.ident;
    if let Some(attr) = input.attrs.iter().find(|a| a.path().is_ident("mfdk")) {
        return Err(Error::new_spanned(
            attr,
            "Snapshot takes `#[mfdk(skip)]` on a field only",
        ));
    }
    let Data::Struct(data) = &input.data else {
        return Err(Error::new(name.span(), "Snapshot derives on a struct"));
    };
    let krate = krate();
    let k = quote!(#krate::signal);
    let (mut copies, mut restores, mut prefaults) = (Vec::new(), Vec::new(), Vec::new());
    for (i, f) in data.fields.iter().enumerate() {
        let mut skip = false;
        attrs::each(&f.attrs, &["skip"], |_, _| {
            skip = true;
            Ok(())
        })?;
        if skip {
            continue;
        }
        let member = match &f.ident {
            Some(ident) => quote!(#ident),
            None => {
                let index = syn::Index::from(i);
                quote!(#index)
            }
        };
        let ty = &f.ty;
        let (field, field_mut) = (quote!(&self.#member), quote!(&mut self.#member));
        copies.push(quote_spanned!(ty.span()=> <#ty as #k::Snapshot>::copy(#field, out);));
        restores
            .push(quote_spanned!(ty.span()=> <#ty as #k::Snapshot>::restore(#field_mut, input)?;));
        prefaults.push(quote_spanned!(ty.span()=> <#ty as #k::Snapshot>::prefault(#field_mut);));
    }
    let (out, input) = if copies.is_empty() {
        (quote!(_), quote!(_))
    } else {
        (quote!(out), quote!(input))
    };
    // A joiner builds a signal state, and a list grows by an item, with
    // `Default`.
    let blank = quote_spanned!(name.span()=> <#name as ::core::default::Default>::default());
    Ok(quote! {
        #[automatically_derived]
        impl #k::Snapshot for #name {
            fn copy(&self, #out: &mut #k::Writer<'_>) {
                #(#copies)*
            }

            fn restore(
                &mut self,
                #input: &mut #k::Reader<'_>,
            ) -> ::core::result::Result<(), #k::Undecodable> {
                #(#restores)*
                ::core::result::Result::Ok(())
            }

            fn blank() -> #name {
                #blank
            }

            fn prefault(&mut self) {
                #(#prefaults)*
            }
        }
    })
}

/// `#[derive(Telemetry)]`: the fields in the order of their names, as the
/// descriptor's object holds them.
pub fn telemetry(input: &DeriveInput) -> Result<TokenStream> {
    no_generics(input)?;
    let name = &input.ident;
    let Data::Struct(syn::DataStruct {
        fields: Fields::Named(fields),
        ..
    }) = &input.data
    else {
        return Err(Error::new(
            name.span(),
            "Telemetry derives on a struct with named fields",
        ));
    };
    let krate = krate();
    let k = quote!(#krate::telemetry);
    let mut fields: Vec<_> = (fields.named.iter())
        .map(|f| (f.ident.as_ref().expect("named"), &f.ty))
        .collect();
    fields.sort_by_key(|(ident, _)| attrs::wire(ident));
    let types = fields.iter().map(|(ident, ty)| {
        let wire = attrs::wire(ident);
        quote_spanned!(ty.span()=> (
            ::std::borrow::Cow::Borrowed(#wire),
            <#ty as #k::Telemetry>::TYPE,
        ))
    });
    let sizes = fields
        .iter()
        .map(|(_, ty)| quote!(<#ty as #k::Telemetry>::WORDS));
    let words = fields.iter().map(|(ident, ty)| {
        quote_spanned!(ty.span()=>
            let words = <#ty as #k::Telemetry>::WORDS;
            if i < words {
                return <#ty as #k::Telemetry>::word(&self.#ident, i);
            }
            let i = i - words;
        )
    });
    Ok(quote! {
        #[automatically_derived]
        impl #k::Telemetry for #name {
            const TYPE: #k::TelemetryType = {
                const FIELDS: &[#k::Field] = &[#(#types),*];
                #k::TelemetryType::Struct(::std::borrow::Cow::Borrowed(FIELDS))
            };
            const WORDS: usize = 0 #(+ #sizes)*;

            fn word(&self, i: usize) -> u64 {
                #(#words)*
                let _ = i;
                0
            }
        }
    })
}

/// `#[mfdk::function(name = "..", compute_version = N)]`.
pub fn function(args: TokenStream, item: TokenStream) -> Result<TokenStream> {
    let mut name: Option<LitStr> = None;
    let mut version: Option<u32> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("name") && name.is_none() {
            let lit: LitStr = meta.value()?.parse()?;
            if !attrs::function_name(&lit.value()) {
                return Err(Error::new(
                    lit.span(),
                    "a function name is a DNS label: at most 63 lower-case letters, digits and hyphens, starting with a letter and ending with a letter or digit",
                ));
            }
            name = Some(lit);
            Ok(())
        } else if meta.path.is_ident("compute_version") && version.is_none() {
            version = Some(meta.value()?.parse::<LitInt>()?.base10_parse()?);
            Ok(())
        } else {
            Err(meta.error("expected `name = \"..\"` and `compute_version = N`, each once"))
        }
    });
    syn::parse::Parser::parse2(parser, args)?;
    let (Some(name), Some(version)) = (name, version) else {
        return Err(Error::new(
            Span::call_site(),
            "`#[mfdk::function]` needs `name = \"..\"` and `compute_version = N`",
        ));
    };
    let parsed: DeriveInput = syn::parse2(item.clone())?;
    no_generics(&parsed)?;
    let (k, ident) = (krate(), &parsed.ident);
    Ok(quote! {
        #item

        #[automatically_derived]
        impl #k::declare::Function for #ident {
            const NAME: &'static str = #name;
            const COMPUTE_VERSION: u32 = #version;

            #[allow(clippy::needless_borrow, reason = "the probe's autoref picks Found or Missing")]
            fn mfdk_snapshot() -> bool {
                #[allow(unused_imports, reason = "the probe uses one of the two traits")]
                use #k::signal::probe::{Found as _, Missing as _};
                (&#k::signal::probe::Probe::<#ident>::new())
                    .mfdk_probe()
                    .is_some()
            }
        }

        /// The function's entry points: not generic and never inlined, so
        /// every binary that runs the function calls the same compiled
        /// code from this crate.
        #[automatically_derived]
        impl #ident {
            #[doc(hidden)]
            #[inline(never)]
            pub fn mfdk_reduce(
                s: &mut <#ident as #k::describe::Component>::State,
                cmd: &<#ident as #k::describe::Component>::Command,
                ctx: &#k::reduce::ApplyCtx<'_, <#ident as #k::describe::Component>::Config>,
            ) -> ::core::result::Result<(), #k::reduce::Reject> {
                <#ident as #k::describe::Component>::reduce(s, cmd, ctx)
            }

            #[doc(hidden)]
            #[inline(never)]
            pub fn mfdk_derive(
                s: &<#ident as #k::describe::Component>::State,
                cfg: &<#ident as #k::describe::Component>::Config,
            ) -> <#ident as #k::describe::Component>::Params {
                <#ident as #k::describe::Component>::derive(s, cfg)
            }

            #[doc(hidden)]
            #[inline(never)]
            pub fn mfdk_process(
                &mut self,
                t: &mut #k::tick::Tick<'_>,
                p: &<#ident as #k::describe::Component>::Params,
            ) -> #k::tick::Outcome {
                <#ident as #k::describe::Component>::process(self, t, p)
            }
        }

        #[automatically_derived]
        impl #k::tick::Entry for #ident {
            fn mfdk_process(
                &mut self,
                t: &mut #k::tick::Tick<'_>,
                p: &<#ident as #k::describe::Component>::Params,
            ) -> #k::tick::Outcome {
                #ident::mfdk_process(self, t, p)
            }

            #[allow(clippy::needless_borrow, reason = "the probe's autoref picks Found or Missing")]
            fn mfdk_signal(&mut self) -> ::core::option::Option<&mut dyn #k::signal::Snapshot> {
                #[allow(unused_imports, reason = "the probe uses one of the two traits")]
                use #k::signal::probe::{Found as _, Missing as _};
                (&#k::signal::probe::Probe::<#ident>::new())
                    .mfdk_probe()
                    .map(|get| get(self))
            }
        }

        #[automatically_derived]
        impl #k::reduce::EntryPoints for #ident {
            fn run_reduce(
                s: &mut <#ident as #k::describe::Component>::State,
                cmd: &<#ident as #k::describe::Component>::Command,
                ctx: &#k::reduce::ApplyCtx<'_, <#ident as #k::describe::Component>::Config>,
            ) -> ::core::result::Result<(), #k::reduce::Reject> {
                #ident::mfdk_reduce(s, cmd, ctx)
            }

            fn run_derive(
                s: &<#ident as #k::describe::Component>::State,
                cfg: &<#ident as #k::describe::Component>::Config,
            ) -> <#ident as #k::describe::Component>::Params {
                #ident::mfdk_derive(s, cfg)
            }
        }

        /// The committed descriptor and lock are the ones `describe`
        /// declares; `MFDK_BLESS=1` rewrites them. The directory is the
        /// one cargo runs the test in: a build reused after the crate
        /// moved keeps the compile-time one.
        #[cfg(test)]
        #[test]
        fn mfdk_descriptor_is_current() {
            let dir = ::std::env::var("CARGO_MANIFEST_DIR")
                .unwrap_or_else(|_| ::core::env!("CARGO_MANIFEST_DIR").to_owned());
            #k::descriptor::assert_current::<#ident>(&dir);
        }
    })
}

fn command_name(
    variant: &syn::Variant,
    names: &mut std::collections::BTreeSet<String>,
) -> Result<(CommandAttrs, String)> {
    let a = command_attrs(variant)?;
    let wire = a
        .name
        .as_ref()
        .map_or_else(|| attrs::snake_case(&variant.ident), LitStr::value);
    let span = a.name.as_ref().map_or(variant.ident.span(), LitStr::span);
    if !declare::command_name(&wire) {
        return Err(Error::new(
            span,
            "the variant's command name needs `#[mfdk(name = \"..\")]`",
        ));
    }
    if !names.insert(wire.clone()) {
        return Err(Error::new(span, format!("command `{wire}` declared twice")));
    }

    Ok((a, wire))
}
