// SPDX-License-Identifier: GPL-3.0-or-later

use std::error::Error;
use std::io;
use xenora_loader::{
    ExplicitModuleImage, GuestMemory, MemoryError, MemoryPermissions, ModuleReservation, ParsedPe,
    parse_tls_directory, prepare_module_tls,
};

const TLS_ARRAY: u64 = 0x3_1000_0000;
const PAYLOAD_BASE: u64 = 0x6_0000_0000;
const PAGE_STEP: usize = 4 * 1024;
const TEMPLATE: [u8; 12] = [0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0];

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() != 4 {
        return Err(io::Error::other("usage: probe IMAGE 0|32|96 tls|no-tls").into());
    }
    let mib = match args[2].to_str() {
        Some("0") => 0,
        Some("32") => 32,
        Some("96") => 96,
        _ => return Err(io::Error::other("payload size must be 0, 32 or 96 MiB").into()),
    };
    let has_tls = match args[3].to_str() {
        Some("tls") => true,
        Some("no-tls") => false,
        _ => return Err(io::Error::other("expected tls or no-tls").into()),
    };

    let bytes = std::fs::read(&args[1])?;
    let pe = ParsedPe::parse(&bytes)?;
    let mut memory = GuestMemory::new();
    let entry_point = pe.map_into_memory(&bytes, &mut memory, pe.image_base)?;
    let index_address = parse_tls_directory(&bytes, &pe)?.map(|tls| tls.index_address);
    assert_eq!(index_address.is_some(), has_tls);
    if let Some(address) = index_address {
        memory.write_u32(address, 0xCAFE_BABE)?;
    }
    let image = ExplicitModuleImage {
        pe: &pe,
        bytes: &bytes,
    };
    let reservation = ModuleReservation {
        image_index: 0,
        base: pe.image_base,
        end: pe.image_base + u64::from(pe.size_of_image),
        used_preferred_base: true,
        entry_point,
    };

    let len = mib * 1024 * 1024;
    if len > 0 {
        memory.map_region(PAYLOAD_BASE, len, MemoryPermissions::READ_WRITE)?;
        // Commit every page before preparation, avoiding an initial payload Vec.
        for (page, offset) in (0..len).step_by(PAGE_STEP).enumerate() {
            memory.write_u8(PAYLOAD_BASE + offset as u64, (page % 251 + 1) as u8)?;
        }
    }

    assert_eq!(
        memory.read_u64(TLS_ARRAY),
        Err(MemoryError::UnmappedAddress(TLS_ARRAY))
    );
    let reports = prepare_module_tls(&[image], &[reservation], &mut memory, TLS_ARRAY)?;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].image_index, 0);
    if has_tls {
        let prepared = reports[0].prepared.as_ref().expect("static TLS report");
        let storage = prepared.storage.expect("module storage");
        assert_eq!(prepared.tls_index, 0);
        assert_eq!(Some(prepared.index_address), index_address);
        assert_eq!(memory.read_u32(prepared.index_address)?, prepared.tls_index);
        assert_eq!(memory.read_u64(TLS_ARRAY)?, storage.base);
        assert_eq!(storage.template_bytes, TEMPLATE.len() as u64);
        assert_eq!(storage.zero_fill_bytes, 0);
        let mut raw_template = [0; TEMPLATE.len()];
        memory.read_bytes(storage.base, &mut raw_template)?;
        assert_eq!(raw_template, TEMPLATE);
        assert!(prepared.callbacks.is_empty());
    } else {
        assert!(reports[0].prepared.is_none());
        assert_eq!(
            memory.read_u64(TLS_ARRAY),
            Err(MemoryError::UnmappedAddress(TLS_ARRAY))
        );
    }

    for (page, offset) in (0..len).step_by(PAGE_STEP).enumerate() {
        assert_eq!(
            memory.read_u8(PAYLOAD_BASE + offset as u64)?,
            (page % 251 + 1) as u8
        );
    }
    println!("correct payload_mib={mib} tls={has_tls}");
    Ok(())
}
