#[test]
fn pointer_encoding_services_round_trip_through_bound_imports() {
    let image = build(&[
        ("kernel32.dll", Symbol::Name("EncodePointer")),
        ("kernel32.dll", Symbol::Name("DecodePointer")),
    ]);
    let (mut registry, _, _state) = standard_with_state(0);
    let (result, mut memory) = bind(&mut registry, &image);
    assert_eq!(result, Ok(2));
    memory
        .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    // The service dispatcher reads the caller-owned 32-byte home area.
    for slot in 0..4 {
        memory
            .write_u64(STACK_TOP + slot * 8, 0x7000 + slot)
            .unwrap();
    }
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    engine.set_import_registry(registry);

    let pointer = 0x1_4000_1234;
    let encoded = call_bound_slot(&mut engine, &mut memory, 0, pointer);
    assert_ne!(encoded, pointer, "the cookie must transform the pointer");
    assert_eq!(
        call_bound_slot(&mut engine, &mut memory, 1, encoded),
        pointer
    );
}
