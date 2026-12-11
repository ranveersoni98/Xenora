use std::{hint::black_box, time::Instant};
use xenora_streaming::decode_archive;

fn main() {
    const CHUNK: usize = 1024 * 1024;
    let literal = std::env::var("AURORA_CASE").as_deref() == Ok("literal");
    let mut chunk = Vec::with_capacity(CHUNK);
    let block = if literal {
        chunk.extend((0..CHUNK).map(|index| ((index * 17 + index / 251) & 255) as u8));
        let mut encoded = vec![0xf0];
        let extension = CHUNK - 15;
        encoded.extend(std::iter::repeat_n(255, extension / 255));
        encoded.push((extension % 255) as u8);
        encoded.extend_from_slice(&chunk);
        encoded
    } else {
        chunk.extend(std::iter::repeat_n(0xa7, CHUNK - 5));
        chunk.extend_from_slice(&[0, 255, 128, 33, 10]);
        let mut encoded = vec![0x1f, 0xa7, 1, 0];
        let extension = (CHUNK - 5) - 1 - 19;
        encoded.extend(std::iter::repeat_n(255, extension / 255));
        encoded.push((extension % 255) as u8);
        encoded.extend_from_slice(&[0x50, 0, 255, 128, 33, 10]);
        encoded
    };
    let mut archive = b"XSTRM01\0".to_vec();
    archive.extend_from_slice(&8u32.to_le_bytes());
    for _ in 0..8 {
        archive.extend_from_slice(&[3, 0, 0, 0]);
        archive.extend_from_slice(&(CHUNK as u32).to_le_bytes());
        archive.extend_from_slice(&(block.len() as u32).to_le_bytes());
        archive.extend_from_slice(&block);
    }
    let mut expected = Vec::with_capacity(8 * CHUNK);
    for _ in 0..8 {
        expected.extend_from_slice(&chunk);
    }
    assert_eq!(decode_archive(&archive).expect("archive"), expected);
    for _ in 0..2 {
        black_box(decode_archive(black_box(&archive)).expect("warmup"));
    }
    let samples = std::env::var("AURORA_SAMPLES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(10);
    for iteration in 0..samples {
        let start = Instant::now();
        let output = decode_archive(black_box(&archive)).expect("decode");
        let elapsed = start.elapsed();
        assert_eq!(output, expected);
        println!("{iteration},{}", elapsed.as_nanos());
        black_box(output);
    }
}
