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

default_expr!(DefaultOutsideRange, 16);
rational_ty!(MalformedRational, mfdk::Rational);
ranged_ty!(ZeroOutsideRange, u8);
ranged_ty!(OptionalLevel, Option<u8>);

fn main() {}
