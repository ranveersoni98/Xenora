#[cfg(test)]
mod wave80_lifecycle_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn wave80_internal_process_queue_is_not_guest_leak() {
        let mut queues = QueueHandles::default();

        let internal = queues.ensure_process_queue();
        assert_ne!(internal, 0);

        assert_eq!(queues.active_runtime_resources(), 0);

        let mut memory = GuestMemory::new();

        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        assert!(queues.get_process_queue(0x1000, &mut memory));

        let duplicate = memory.read_u64(0x1000).unwrap();

        assert_ne!(duplicate, 0);
        assert_ne!(duplicate, internal);
        assert_eq!(queues.active_runtime_resources(), 1);

        queues.close(duplicate);

        assert_eq!(queues.active_runtime_resources(), 0);

        queues.close_all();

        assert_eq!(queues.active_runtime_resources(), 0);
    }
}
