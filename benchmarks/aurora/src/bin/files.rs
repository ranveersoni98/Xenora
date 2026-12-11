use std::{env, fs, hint::black_box, time::Instant};
use xenora_streaming::lz4frame::decode_lz4_frame;

fn main() {
    let args: Vec<_> = env::args_os().collect();
    assert_eq!(args.len(), 3, "usage: files FRAME EXPECTED");
    let frame = fs::read(&args[1]).expect("read frame");
    let expected = fs::read(&args[2]).expect("read expected bytes");
    assert_eq!(decode_lz4_frame(&frame).expect("decode"), expected);
    for _ in 0..2 {
        black_box(decode_lz4_frame(black_box(&frame)).expect("warmup"));
    }
    for iteration in 0..10 {
        let start = Instant::now();
        let output = decode_lz4_frame(black_box(&frame)).expect("decode");
        let elapsed = start.elapsed();
        assert_eq!(output, expected);
        println!("{iteration},{}", elapsed.as_nanos());
        black_box(output);
    }
}
