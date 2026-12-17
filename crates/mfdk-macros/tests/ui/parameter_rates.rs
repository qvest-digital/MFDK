use mfdk::Rational;

#[derive(mfdk::Parameters)]
struct NotARational {
    #[mfdk(change = breaking, default = 50, rates = ["50/1"])]
    rate: u32,
}

#[derive(mfdk::Parameters)]
struct DefaultOutside {
    #[mfdk(change = breaking, default = "50/1", rates = ["25/1", "60000/1001"])]
    rate: Rational,
}

#[derive(mfdk::Parameters)]
struct Repeated {
    #[mfdk(change = breaking, default = "50/1", rates = ["50/1", "50/1"])]
    rate: Rational,
}

#[derive(mfdk::Parameters)]
struct NotARate {
    #[mfdk(change = breaking, default = "50/1", rates = ["50/1", "50/0"])]
    rate: Rational,
}

#[derive(mfdk::Parameters)]
struct Empty {
    #[mfdk(change = breaking, default = "50/1", rates = [])]
    rate: Rational,
}

fn main() {}
