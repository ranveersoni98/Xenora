use std::{hint::black_box, time::Instant};
use xenora_streaming::lz4frame::decode_lz4_frame;
fn main() {
    let pattern: Vec<u8> = (0..64).map(|x| x ^ 0x35).collect();
    let mut block = vec![0xff, 49];
    block.extend_from_slice(&pattern);
    block.extend_from_slice(&64u16.to_le_bytes());
    let mut extra = 65536 - 64 - 5 - 4 - 15;
    while extra >= 255 {
        block.push(255);
        extra -= 255;
    }
    block.push(extra as u8);
    block.push(0x50);
    for i in 65531..65536 {
        block.push(pattern[i % 64]);
    }
    let mut frame = vec![0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82];
    for _ in 0..64 {
        frame.extend_from_slice(&(block.len() as u32).to_le_bytes());
        frame.extend_from_slice(&block);
    }
    frame.extend_from_slice(&0u32.to_le_bytes());
    let expected: Vec<u8> = (0..4194304).map(|i| pattern[i % 64]).collect();
    assert_eq!(decode_lz4_frame(&frame).unwrap(), expected);
    for _ in 0..2 {
        black_box(decode_lz4_frame(black_box(&frame)).unwrap());
    }
    for n in 0..10 {
        let start = Instant::now();
        let out = decode_lz4_frame(black_box(&frame)).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(out, expected);
        println!("{n},{}", elapsed.as_nanos());
        black_box(out);
    }
}
