/*
 *       tools/panic_qr_test.rs
 *       Host tests of the QR encoder of the panic screen
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

#[path = "../src/panic/qr.rs"]
mod qr;

fn sample(length: usize) -> Vec<u8> {
    (0..length).map(|index| b' ' + (index * 7 % 95) as u8).collect()
}

/// FNV-1a of the modules, row by row.
fn fingerprint(code: &qr::Code) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for y in 0..code.size() {
        for x in 0..code.size() {
            hash = (hash ^ u64::from(code.dark(x, y))).wrapping_mul(0x100_0000_01b3);
        }
    }
    hash
}

/// Codes of these texts were read back by ZXing when this list was made: one
/// of every version, filled up. An encoder that changes one must be checked
/// with a decoder again (print the modules with `--nocapture`).
#[test]
fn known_codes() {
    let mut code = Box::new(qr::Code::new());
    for (length, size, expected) in KNOWN {
        assert!(code.encode(&sample(length)));
        println!("({length}, {}, {:#018x}),", code.size(), fingerprint(&code));
        if std::env::var_os("QR_PRINT").is_some() {
            for y in 0..code.size() {
                let row: String = (0..code.size())
                    .map(|x| if code.dark(x, y) { '1' } else { '0' })
                    .collect();
                println!("{row}");
            }
        }
        assert_eq!(code.size(), size);
        assert!(expected == 0 || fingerprint(&code) == expected, "{length} bytes");
    }
}

#[test]
fn capacity() {
    let mut code = Box::new(qr::Code::new());
    assert!(code.encode(&[]));
    assert_eq!(code.size(), 21);
    assert!(code.encode(&sample(qr::CAPACITY)));
    assert!(!code.encode(&sample(qr::CAPACITY + 1)));
}

const KNOWN: [(usize, usize, u64); 20] = [
    (17, 21, 0x6b086014f7911077),
    (32, 25, 0x5499b2e9fe287b8d),
    (53, 29, 0xec8495fedde52d81),
    (78, 33, 0x188d6ec07809e2d1),
    (106, 37, 0x14a83d6ef5dcff1f),
    (134, 41, 0x1b2bd301176ee59f),
    (154, 45, 0x0b4634cb943ba71b),
    (192, 49, 0x7f620c3dae87f5e5),
    (230, 53, 0x6be52e4a78ca3455),
    (271, 57, 0x3daa8fdf63c4e2db),
    (321, 61, 0xcd36a394532b7731),
    (367, 65, 0x257141b3b5ecfc07),
    (425, 69, 0x6573b9576f2f6831),
    (458, 73, 0x6ca5ab94ef83e7cd),
    (520, 77, 0xc1d3c53003dfb139),
    (586, 81, 0x5c3e4faddce560ef),
    (644, 85, 0x93a7a940323437f1),
    (718, 89, 0x3ec936b90fe04537),
    (792, 93, 0x2e731f6da26d4a11),
    (858, 97, 0xaafcc03c6cca64b1),
];
