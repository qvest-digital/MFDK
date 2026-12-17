#![allow(unused_parens)]

macro_rules! default_expr {
    ($name:ident, $d:expr) => {
        #[derive(mfdk::State)]
        pub struct $name {
            #[mfdk(default = $d, range = 1..=15)]
            pub level: u8,
        }
    };
}

macro_rules! rational_ty {
    ($name:ident, $t:ty) => {
        #[derive(mfdk::State)]
        pub struct $name {
            #[mfdk(default = "fifty")]
            pub rate: $t,
        }
    };
}

macro_rules! ranged_ty {
    ($name:ident, $t:ty) => {
        #[derive(mfdk::State)]
        pub struct $name {
            #[mfdk(range = 1..=15)]
            pub level: $t,
        }
    };
}

macro_rules! rational_default {
    ($name:ident, $d:expr) => {
        #[derive(mfdk::State)]
        pub struct $name {
            #[mfdk(default = $d)]
            pub rate: mfdk::Rational,
        }
    };
}

default_expr!(DefaultOutsideRange, 16);
default_expr!(ParenDefaultOutsideRange, (16));
rational_ty!(MalformedRational, mfdk::Rational);
rational_default!(MalformedRationalExpr, "fifty");
ranged_ty!(ZeroOutsideRange, u8);
ranged_ty!(ParenZeroOutsideRange, (u8));
ranged_ty!(OptionalLevel, Option<u8>);

fn main() {}
