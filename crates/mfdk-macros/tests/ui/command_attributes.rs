pub struct Out;

impl mfdk::OutputName for Out {
    fn output_name(&self) -> &str {
        "out"
    }
}

pub const VIDEO: Out = Out;

#[derive(mfdk::Commands)]
pub enum NoModes {
    #[mfdk(timing(modes = []))]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum ModeTwice {
    #[mfdk(timing(modes = [absolute, absolute]))]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum UnknownMode {
    #[mfdk(timing(modes = [later]))]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum UnknownTimingKey {
    #[mfdk(timing(quantise = 1))]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum UnknownUiKey {
    #[mfdk(ui(colour = "red"))]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum ZeroRate {
    #[mfdk(ui(continuous, max_rate_hz = 0))]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum OutputTwice {
    #[mfdk(affects = [VIDEO, VIDEO])]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum KeyNotAString {
    #[mfdk(keys = [gain])]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum NameNotACommandName {
    #[mfdk(name = "Go")]
    Go {},
}

#[derive(mfdk::Commands)]
pub enum VariantNotACommandName {
    _Go {},
}

#[derive(mfdk::Commands)]
pub enum ArgumentDefaultOutsideRange {
    Go {
        #[mfdk(default = 0, range = 1..=5)]
        step: u8,
    },
}

#[derive(mfdk::Commands)]
pub enum Empty {}

fn main() {}
