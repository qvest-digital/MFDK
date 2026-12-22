//! `mfdk_secret` copies a declared secret's key into the caller's buffer
//! as the runtime last read it, and says how long it is.

use std::ffi::CString;
use std::{fs, ptr};

use mfdk_c::bindings::{MFDK_ERR_ARG, MFDK_ERR_SHORT, MFDK_MISSING, MFDK_OK, mfdk_status};
use mfdk_c::mfdk_secret;
use mfdk_runtime::obs::{self, Booking};
use serde_json::json;

fn secret(name: &str, key: &str, buf: &mut [u8], len: &mut usize) -> mfdk_status {
    let (name, key) = (CString::new(name).unwrap(), CString::new(key).unwrap());
    // SAFETY: two strings, buf.len() bytes at buf and a size_t.
    unsafe {
        mfdk_secret(
            name.as_ptr(),
            key.as_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            len,
        )
    }
}

#[test]
fn a_declared_secret_is_copied_into_a_buffer_it_fits() {
    let (mut buf, mut len) = ([0u8; 8], 0);
    assert_eq!(
        secret("license", "key", &mut buf, &mut len),
        MFDK_MISSING as mfdk_status
    );

    let d = json!({
        "function": {"name": "f", "computeVersion": 1},
        "secrets": [{"name": "license", "keys": ["key", "empty"]}],
    });
    let b = Booking {
        descriptor: &d,
        profile: "singleton",
        slot: 0,
        key: String::new(),
        config_hash: None,
        peers: Vec::new(),
        inputs: Vec::new(),
        outputs: Vec::new(),
        input_histogram: false,
        tick_ns: 20_000_000,
    };
    let o = obs::start(&b, Some("127.0.0.1:0")).unwrap();
    let dir = std::env::temp_dir().join(format!("mfdk-secret-{}", std::process::id()));
    fs::create_dir_all(dir.join("license")).unwrap();
    fs::write(dir.join("license/key"), "0123456789").unwrap();
    fs::write(dir.join("license/empty"), "").unwrap();
    // Declared, not read yet.
    assert_eq!(
        secret("license", "key", &mut buf, &mut len),
        MFDK_MISSING as mfdk_status
    );
    o.secrets.reload(&dir);
    fs::remove_dir_all(&dir).unwrap();

    assert_eq!(secret("license", "key", &mut buf, &mut len), MFDK_ERR_SHORT);
    assert_eq!((len, buf), (10, [0; 8]));
    let mut big = [0u8; 16];
    assert_eq!(
        secret("license", "key", &mut big, &mut len),
        MFDK_OK as mfdk_status
    );
    assert_eq!(&big[..len], b"0123456789");
    // Its length alone, into no buffer.
    let mut none: [u8; 0] = [];
    assert_eq!(
        secret("license", "key", &mut none, &mut len),
        MFDK_ERR_SHORT
    );
    assert_eq!(len, 10);
    assert_eq!(
        secret("license", "id", &mut big, &mut len),
        MFDK_MISSING as mfdk_status
    );
    assert_eq!(
        secret("other", "key", &mut big, &mut len),
        MFDK_MISSING as mfdk_status
    );

    let name = CString::new("license").unwrap();
    // An empty value fits in no buffer at all.
    let empty = CString::new("empty").unwrap();
    // SAFETY: two strings, no buffer of capacity 0, and a size_t.
    let fits = unsafe { mfdk_secret(name.as_ptr(), empty.as_ptr(), ptr::null_mut(), 0, &mut len) };
    assert_eq!((fits, len), (MFDK_OK as mfdk_status, 0));
    // SAFETY: NULL where the call refuses it.
    let null = unsafe { mfdk_secret(name.as_ptr(), ptr::null(), big.as_mut_ptr(), 16, &mut len) };
    assert_eq!(null, MFDK_ERR_ARG);
    // SAFETY: as above.
    let null = unsafe { mfdk_secret(name.as_ptr(), name.as_ptr(), ptr::null_mut(), 16, &mut len) };
    assert_eq!(null, MFDK_ERR_ARG);
}
