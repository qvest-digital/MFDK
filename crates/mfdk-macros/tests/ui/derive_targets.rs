#[derive(mfdk::Parameters)]
pub enum ParametersOnAnEnum {
    A,
}

#[derive(mfdk::Commands)]
pub struct CommandsOnAStruct {
    pub a: u8,
}

#[derive(mfdk::State)]
pub union StateOnAUnion {
    pub a: u8,
}

#[derive(Clone, Copy, mfdk::Telemetry)]
pub struct TelemetryOnATuple(f32);

fn main() {}
