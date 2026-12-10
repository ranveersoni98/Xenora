#[cfg(test)]
mod wave73_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn wave73_process_queue_owns_independent_handles() {
        let mut queues = QueueHandles::default();
        let mut memory = GuestMemory::new();

        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        queues.set_process_queue(0);
        assert!(!queues.get_process_queue(0x1000, &mut memory));
        assert_eq!(memory.read_u64(0x1000).unwrap(), 0);

        queues
            .open(None, None, [MANUAL, MANUAL], 0x1000, &mut memory)
            .unwrap();

        let original = memory.read_u64(0x1000).unwrap();
        let object = queues.queues[&original].id;

        queues.set_process_queue(original);

        let owned = queues.process_queue();

        assert_ne!(original, owned);
        assert_eq!(queues.queues[&owned].id, object);

        queues.close(original);

        assert!(queues.contains(owned));

        assert!(queues.get_process_queue(0x1008, &mut memory));

        let returned = memory.read_u64(0x1008).unwrap();

        assert_ne!(returned, owned);
        assert_eq!(queues.queues[&returned].id, object);

        queues.close(returned);

        assert!(queues.contains(owned));

        queues.set_process_queue(0);

        assert_eq!(queues.open_count(), 0);
        assert_eq!(queues.process_queue(), 0);

        assert!(!queues.get_process_queue(0x1008, &mut memory));
        assert_eq!(memory.read_u64(0x1008).unwrap(), 0);
    }
}
