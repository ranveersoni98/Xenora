// SPDX-License-Identifier: GPL-3.0-or-later
//! Golden vectors and independent-oracle checks for the Zstandard, LZ4 and
//! DEFLATE encoders and decoders.
//!
//! Two layers:
//!
//! * Always on: every row of `tests/golden/manifest.txt` is regenerated from
//!   its generator, encoded, and compared byte for byte with the committed
//!   golden file, which is then decoded. This pins encoder output and checks
//!   the decoders against bytes that `codec_oracles.py check-goldens` has
//!   already had decoded by libzstd, liblz4 and zlib.
//! * `live_independent_oracles` (ignored): runs the Python oracle in both
//!   directions against the real `zstd` and `lz4` tools and Python's `zlib`.
//!   It is ignored because CI images may lack those tools, and it fails
//!   rather than skips when they are missing. Run it with
//!   `cargo test -p xenora-compress --test codec_oracles -- --ignored`.
//!
//! The generators below must stay identical to the ones in
//! `codec_oracles.py`; the CRC-32 recorded in the manifest is computed from
//! the Rust plaintext on regeneration and recomputed from the Python
//! plaintext on every `check-goldens`, so a drift is caught.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use xenora_compress::crc32::crc32;
use xenora_compress::deflate::{
    Container, Deflater, GzipHeader, deflate_with_dictionary, gzip_compress, gzip_decompress,
    inflate_with_dictionary, zlib_decompress_with_dictionary,
};
use xenora_compress::lz4::{
    self, BlockSize, DecodeOptions, FrameOptions, compress_block_with_dictionary, compress_frame,
    decompress_block_with_dictionary, decompress_frames,
};
use xenora_compress::zstd::encode::{EncodeOptions, TablePolicy, compress_with};
use xenora_compress::zstd::{decode_bounded, decode_with_dictionary_bounded};

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

// ---------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------

const WORDS: [&str; 12] = [
    "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
    "lambda", "mu",
];

fn xorshift(seed: u64) -> impl FnMut() -> u64 {
    let mut state = seed.max(1);
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    }
}

fn generate(spec: &str, root: &Path) -> Vec<u8> {
    let (kind, rest) = spec.split_once(':').unwrap_or((spec, ""));
    match kind {
        "empty" => Vec::new(),
        "rle" => {
            let (byte, len) = rest.split_once(':').unwrap();
            vec![byte.parse().unwrap(); len.parse().unwrap()]
        }
        "noise" => {
            let (seed, len) = rest.split_once(':').unwrap();
            let mut next = xorshift(seed.parse().unwrap());
            (0..len.parse::<usize>().unwrap())
                .map(|_| (next() >> 24) as u8)
                .collect()
        }
        "text" => {
            let (seed, len) = rest.split_once(':').unwrap();
            let len: usize = len.parse().unwrap();
            let mut next = xorshift(seed.parse().unwrap());
            let mut out = Vec::new();
            while out.len() < len {
                out.extend_from_slice(WORDS[(next() >> 20) as usize % WORDS.len()].as_bytes());
                out.push(b' ');
            }
            out.truncate(len);
            out
        }
        "repeat" => {
            let (len, inner) = rest.split_once(':').unwrap();
            let unit = generate(inner, root);
            assert!(!unit.is_empty(), "repeat of nothing: {spec}");
            unit.iter()
                .copied()
                .cycle()
                .take(len.parse().unwrap())
                .collect()
        }
        "slice" => {
            let mut parts = rest.splitn(3, ':');
            let start: usize = parts.next().unwrap().parse().unwrap();
            let len: usize = parts.next().unwrap().parse().unwrap();
            let data = generate(parts.next().unwrap(), root);
            data[start..start + len].to_vec()
        }
        "cat" => rest
            .split(';')
            .flat_map(|part| generate(part, root))
            .collect(),
        "file" => fs::read(root.join(rest)).unwrap(),
        other => panic!("unknown generator {other}"),
    }
}

// ---------------------------------------------------------------------------
// Manifest rows
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Options(HashMap<String, String>);

impl Options {
    fn parse(text: &str) -> Self {
        let mut map = HashMap::new();
        if text != "-" && !text.is_empty() {
            for item in text.split(',') {
                let (key, value) = item.split_once('=').unwrap();
                map.insert(key.to_string(), value.to_string());
            }
        }
        Self(map)
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn num<T: std::str::FromStr>(&self, key: &str, default: T) -> T {
        self.get(key)
            .map_or(default, |value| value.parse().ok().unwrap())
    }

    fn flag(&self, key: &str, default: bool) -> bool {
        self.get(key).map_or(default, |value| value == "1")
    }
}

struct Row {
    name: String,
    codec: String,
    options: Options,
    options_text: String,
    generator: String,
    plain_len: String,
    crc: String,
    encoded_len: String,
    file: String,
}

fn read_manifest(path: &Path) -> (Vec<String>, Vec<Row>) {
    let text = fs::read_to_string(path).unwrap();
    let mut comments = Vec::new();
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') {
            comments.push(line.to_string());
        } else if !line.trim().is_empty() {
            let f: Vec<&str> = line.split('|').collect();
            assert_eq!(f.len(), 8, "bad manifest row: {line}");
            rows.push(Row {
                name: f[0].to_string(),
                codec: f[1].to_string(),
                options: Options::parse(f[2]),
                options_text: f[2].to_string(),
                generator: f[3].to_string(),
                plain_len: f[4].to_string(),
                crc: f[5].to_string(),
                encoded_len: f[6].to_string(),
                file: f[7].to_string(),
            });
        }
    }
    (comments, rows)
}

fn extension(codec: &str) -> &'static str {
    match codec {
        "zstd" => "zst",
        "lz4-frame" => "lz4",
        "lz4-block" => "lz4block",
        "deflate" => "deflate",
        "zlib" => "zlib",
        "gzip" => "gz",
        other => panic!("unknown codec {other}"),
    }
}

// ---------------------------------------------------------------------------
// Encode / decode by codec name
// ---------------------------------------------------------------------------

fn block_size(options: &Options) -> BlockSize {
    match options.get("bs").unwrap_or("4m") {
        "64k" => BlockSize::K64,
        "256k" => BlockSize::K256,
        "1m" => BlockSize::M1,
        "4m" => BlockSize::M4,
        other => panic!("unknown block size {other}"),
    }
}

fn encode(codec: &str, options: &Options, plain: &[u8], root: &Path) -> Vec<u8> {
    let dictionary = options.get("dict").map(|spec| generate(spec, root));
    let dict = dictionary.as_deref();
    let level: u8 = options.num("level", 6);
    match codec {
        "zstd" => compress_with(
            plain,
            &EncodeOptions {
                level: options.num("level", 3),
                checksum: options.flag("checksum", true),
                content_size: options.flag("content_size", true),
                window_log: options.get("window_log").map(|v| v.parse().unwrap()),
                dictionary: dict,
                tables: TablePolicy::Auto,
            },
        )
        .unwrap(),
        "lz4-frame" => compress_frame(
            plain,
            &FrameOptions {
                level: options.num("level", 1),
                block_size: block_size(options),
                independent: options.flag("indep", true),
                block_checksum: options.flag("bc", false),
                content_checksum: options.flag("cc", true),
                content_size: options.flag("cs", false),
                dictionary: dict,
                dictionary_id: options.get("dict_id").map(|v| v.parse().unwrap()),
            },
        )
        .unwrap(),
        "lz4-block" => {
            compress_block_with_dictionary(plain, dict.unwrap_or(&[]), options.num("level", 1))
                .unwrap()
        }
        "deflate" => deflate_with_dictionary(plain, dict.unwrap_or(&[]), level).unwrap(),
        "zlib" => {
            let mut deflater = Deflater::new(level, Container::Zlib).unwrap();
            if let Some(dict) = dict {
                deflater = deflater.with_dictionary(dict).unwrap();
            }
            let mut out = Vec::new();
            deflater.write(plain, &mut out).unwrap();
            deflater.finish(&mut out).unwrap();
            out
        }
        "gzip" => gzip_compress(plain, level, &GzipHeader::default()).unwrap(),
        other => panic!("unknown codec {other}"),
    }
}

fn decode(
    codec: &str,
    options: &Options,
    encoded: &[u8],
    limit: usize,
    root: &Path,
) -> Result<Vec<u8>, String> {
    let dictionary = options.get("dict").map(|spec| generate(spec, root));
    let dict = dictionary.as_deref();
    let described = |e: &dyn std::fmt::Debug| format!("{e:?}");
    match codec {
        "zstd" => match dict {
            Some(dict) => decode_with_dictionary_bounded(encoded, limit, dict),
            None => decode_bounded(encoded, limit),
        }
        .map_err(|e| described(&e)),
        "lz4-frame" => decompress_frames(
            encoded,
            &DecodeOptions {
                max_output: limit,
                dictionary: dict,
            },
        )
        .map_err(|e| described(&e)),
        "lz4-block" => decompress_block_with_dictionary(encoded, dict.unwrap_or(&[]), limit)
            .map_err(|e| described(&e)),
        "deflate" => {
            inflate_with_dictionary(encoded, dict.unwrap_or(&[]), limit).map_err(|e| described(&e))
        }
        "zlib" => zlib_decompress_with_dictionary(encoded, dict.unwrap_or(&[]), limit)
            .map_err(|e| described(&e)),
        "gzip" => gzip_decompress(encoded, limit).map_err(|e| described(&e)),
        other => panic!("unknown codec {other}"),
    }
}

// ---------------------------------------------------------------------------
// Always-on tests
// ---------------------------------------------------------------------------

#[test]
fn goldens_match_the_encoders_and_decode() {
    let root = golden_dir();
    let (_, rows) = read_manifest(&root.join("manifest.txt"));
    assert!(rows.len() >= 25, "manifest lost rows");
    for row in &rows {
        assert_ne!(row.file, "-", "{}: run regenerate_goldens", row.name);
        let plain = generate(&row.generator, &root);
        assert_eq!(
            row.plain_len,
            plain.len().to_string(),
            "{} length",
            row.name
        );
        assert_eq!(
            row.crc,
            format!("{:08x}", crc32(&plain)),
            "{} crc",
            row.name
        );
        let golden = fs::read(root.join(&row.file)).unwrap();
        assert_eq!(
            row.encoded_len,
            golden.len().to_string(),
            "{} encoded length",
            row.name
        );
        let ours = encode(&row.codec, &row.options, &plain, &root);
        assert!(
            ours == golden,
            "{}: encoder output drifted from the golden ({} vs {} bytes); if the change is \
             intended, run regenerate_goldens and then codec_oracles.py check-goldens",
            row.name,
            ours.len(),
            golden.len()
        );
        let decoded = decode(&row.codec, &row.options, &golden, plain.len(), &root)
            .unwrap_or_else(|e| panic!("{}: decode failed: {e}", row.name));
        assert!(decoded == plain, "{}: decoded bytes differ", row.name);
    }
}

#[test]
fn manifest_covers_every_codec_and_feature() {
    let (_, rows) = read_manifest(&golden_dir().join("manifest.txt"));
    for codec in ["zstd", "lz4-frame", "lz4-block", "deflate", "zlib", "gzip"] {
        assert!(
            rows.iter().any(|r| r.codec == codec),
            "no golden for {codec}"
        );
    }
    let has = |codec: &str, needle: &str| {
        rows.iter()
            .any(|r| r.codec == codec && r.options_text.contains(needle))
    };
    assert!(has("zstd", "dict=file:"), "formatted dictionary");
    assert!(has("zstd", "dict=text:"), "raw dictionary");
    assert!(has("lz4-frame", "indep=0"), "linked blocks");
    assert!(has("lz4-frame", "bc=1"), "block checksums");
    assert!(has("lz4-frame", "dict="), "lz4 dictionary");
    assert!(has("lz4-block", "dict="), "lz4 block dictionary");
    assert!(has("zlib", "dict="), "zlib preset dictionary");
    assert!(has("deflate", "dict="), "deflate preset dictionary");
    assert!(rows.iter().any(|r| r.plain_len == "0"), "empty input");
    assert!(
        rows.iter()
            .any(|r| r.codec == "zstd" && r.plain_len.parse::<usize>().unwrap() > 256 * 1024),
        "multi-block zstd"
    );
}

#[test]
fn lz4_xxh32_matches_the_python_implementation() {
    // The Python oracle hand-builds LZ4 frame headers with its own xxHash32;
    // both sides must agree on this known value from the xxHash test suite.
    assert_eq!(lz4::xxh32(b"abc", 0), 0x32d1_53ff);
}

// ---------------------------------------------------------------------------
// Maintenance and live oracle (ignored)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "rewrites tests/golden; run deliberately, then run codec_oracles.py check-goldens"]
fn regenerate_goldens() {
    let root = golden_dir();
    let manifest = root.join("manifest.txt");
    let (comments, rows) = read_manifest(&manifest);
    let mut out = String::new();
    for line in &comments {
        out.push_str(line);
        out.push('\n');
    }
    for row in rows {
        let plain = generate(&row.generator, &root);
        let encoded = encode(&row.codec, &row.options, &plain, &root);
        let file = format!("{}.{}", row.name, extension(&row.codec));
        fs::write(root.join(&file), &encoded).unwrap();
        out.push_str(&format!(
            "{}|{}|{}|{}|{}|{:08x}|{}|{}\n",
            row.name,
            row.codec,
            row.options_text,
            row.generator,
            plain.len(),
            crc32(&plain),
            encoded.len(),
            file
        ));
    }
    fs::write(&manifest, out).unwrap();
}

const EXPORT_DATA: [(&str, &str); 9] = [
    ("empty", "empty"),
    ("one", "rle:7:1"),
    ("zeros", "rle:0:300000"),
    ("abodd", "repeat:2002:cat:rle:97:1;rle:98:1"),
    ("text", "text:11:150000"),
    ("noise", "noise:12:70000"),
    ("small", "text:13:700"),
    (
        "mixed",
        "cat:text:14:60000;noise:15:5000;rle:0:80000;text:14:60000",
    ),
    ("multiblock", "repeat:600000:text:16:30000"),
];

fn python() -> String {
    std::env::var("XENORA_PYTHON").unwrap_or_else(|_| "python3".to_string())
}

fn run_python(arguments: &[&str]) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/codec_oracles.py");
    let output = Command::new(python())
        .arg(&script)
        .args(arguments)
        .output()
        .unwrap_or_else(|e| panic!("could not run {} (set XENORA_PYTHON): {e}", python()));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("{stdout}{stderr}");
    assert!(
        output.status.success(),
        "codec_oracles.py {arguments:?} failed:\n{stdout}\n{stderr}"
    );
}

#[test]
#[ignore = "needs python3 with zlib, plus the zstd and lz4 command line tools; fails if any is missing"]
fn live_independent_oracles() {
    run_python(&["tools"]);
    run_python(&["check-goldens"]);

    let work = std::env::temp_dir().join(format!("xenora-codec-oracles-{}", std::process::id()));
    let incoming = work.join("independent");
    let outgoing = work.join("ours");
    fs::create_dir_all(&outgoing).unwrap();
    run_python(&["produce", incoming.to_str().unwrap()]);

    // Direction 1: encodings made by libzstd, liblz4 and zlib, decoded here.
    let mut checked = 0usize;
    let mut failures = Vec::new();
    for line in fs::read_to_string(incoming.join("index.txt"))
        .unwrap()
        .lines()
    {
        let f: Vec<&str> = line.split('|').collect();
        let (file, codec, options, plain_spec) = (f[0], f[1], Options::parse(f[2]), f[3]);
        let plain = generate(plain_spec, &incoming);
        let encoded = fs::read(incoming.join(file)).unwrap();
        checked += 1;
        match decode(codec, &options, &encoded, plain.len(), &incoming) {
            Ok(decoded) if decoded == plain => {}
            Ok(_) => failures.push(format!("{file}: decoded bytes differ")),
            Err(error) => failures.push(format!("{file}: {error}")),
        }
    }
    println!("decoded {checked} independently produced encodings");
    assert!(
        checked > 600,
        "oracle produced suspiciously few files: {checked}"
    );
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );

    // Direction 2: encodings made here, decoded by the independent tools.
    for dictionary in ["raw.dict", "formatted.dict"] {
        fs::copy(incoming.join(dictionary), outgoing.join(dictionary)).unwrap();
    }
    let mut index = String::new();
    let mut emit = |name: String, codec: &str, options: &str, spec: &str, bytes: Vec<u8>| {
        fs::write(outgoing.join(&name), bytes).unwrap();
        index.push_str(&format!("{name}|{codec}|{options}|{spec}\n"));
    };
    for (label, spec) in EXPORT_DATA {
        let plain = generate(spec, &outgoing);
        for level in [1u8, 3, 5, 9] {
            for (checksum, content) in [(1, 1), (0, 0), (1, 0)] {
                let options = format!("level={level},checksum={checksum},content_size={content}");
                let bytes = encode("zstd", &Options::parse(&options), &plain, &outgoing);
                emit(
                    format!("{label}.{level}.{checksum}{content}.zst"),
                    "zstd",
                    &options,
                    spec,
                    bytes,
                );
            }
        }
        for level in [1u8, 4, 9, 12] {
            for indep in [1, 0] {
                for bs in ["64k", "4m"] {
                    for (bc, cs) in [(0, 0), (1, 1)] {
                        let options =
                            format!("level={level},bs={bs},indep={indep},bc={bc},cs={cs}");
                        let bytes =
                            encode("lz4-frame", &Options::parse(&options), &plain, &outgoing);
                        emit(
                            format!("{label}.{level}.{indep}.{bs}.{bc}{cs}.lz4"),
                            "lz4-frame",
                            &options,
                            spec,
                            bytes,
                        );
                    }
                }
            }
        }
        if plain.len() <= 4 * 1024 * 1024 {
            for level in [1u8, 6, 12] {
                let options = format!("level={level}");
                let bytes = encode("lz4-block", &Options::parse(&options), &plain, &outgoing);
                emit(
                    format!("{label}.{level}.lz4block"),
                    "lz4-block",
                    &options,
                    spec,
                    bytes,
                );
            }
        }
        for level in 0..=9u8 {
            for codec in ["deflate", "zlib", "gzip"] {
                let options = format!("level={level}");
                let bytes = encode(codec, &Options::parse(&options), &plain, &outgoing);
                emit(
                    format!("{label}.{level}.{}", extension(codec)),
                    codec,
                    &options,
                    spec,
                    bytes,
                );
            }
        }
    }
    // Dictionaries.
    let dictionary_cases: [(&str, &str, &str, &str); 12] = [
        (
            "zstd",
            "level=3,dict=file:raw.dict",
            "cat:slice:3000:17000:noise:77:50000;text:18:30000;slice:40000:9000:noise:77:50000",
            "dr3.zst",
        ),
        (
            "zstd",
            "level=9,dict=file:raw.dict",
            "cat:slice:3000:17000:noise:77:50000;text:18:30000;slice:40000:9000:noise:77:50000",
            "dr9.zst",
        ),
        (
            "zstd",
            "level=3,dict=file:formatted.dict",
            "text:19:12000",
            "df3.zst",
        ),
        (
            "zstd",
            "level=9,dict=file:formatted.dict",
            "text:19:12000",
            "df9.zst",
        ),
        (
            "lz4-frame",
            "level=3,indep=1,bs=64k,dict=file:raw.dict",
            "slice:3000:17000:noise:77:50000",
            "d4i.lz4",
        ),
        (
            "lz4-frame",
            "level=9,indep=0,bs=64k,dict=file:raw.dict",
            "slice:3000:17000:noise:77:50000",
            "d4l.lz4",
        ),
        (
            "lz4-block",
            "level=9,dict=file:raw.dict",
            "slice:3000:17000:noise:77:50000",
            "d4b.lz4block",
        ),
        (
            "deflate",
            "level=6,dict=text:900:20000",
            "text:900:9000",
            "dd.deflate",
        ),
        (
            "zlib",
            "level=6,dict=text:900:20000",
            "text:900:9000",
            "dz.zlib",
        ),
        (
            "zlib",
            "level=1,dict=text:900:20000",
            "text:900:9000",
            "dz1.zlib",
        ),
        (
            "zlib",
            "level=9,dict=text:900:20000",
            "text:900:9000",
            "dz9.zlib",
        ),
        (
            "deflate",
            "level=9,dict=text:900:20000",
            "text:900:9000",
            "dd9.deflate",
        ),
    ];
    for (codec, options, spec, name) in dictionary_cases {
        let plain = generate(spec, &outgoing);
        let bytes = encode(codec, &Options::parse(options), &plain, &outgoing);
        emit(name.to_string(), codec, options, spec, bytes);
    }
    fs::write(outgoing.join("index.txt"), &index).unwrap();
    println!("exported {} Rust encodings", index.lines().count());
    run_python(&["verify", outgoing.to_str().unwrap()]);
    let _ = fs::remove_dir_all(&work);
}
