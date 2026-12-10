#[cfg(test)]
mod wave74_tests {
    use super::*;

    #[test]
    fn wave74_default_queue_initializes_once() {
        let mut queues = QueueHandles::default();
        let handle = queues.ensure_process_queue();

        assert_ne!(handle, 0);
        assert_eq!(queues.queues[&handle].modes, [THREAD_POOL, THREAD_POOL]);

        assert_eq!(queues.ensure_process_queue(), handle);
        assert_eq!(queues.open_count(), 1);

        queues.set_process_queue(0);
        assert_eq!(queues.ensure_process_queue(), 0);
        assert_eq!(queues.open_count(), 0);
    }

    #[test]
    fn wave74_explicit_null_prevents_default_creation() {
        let mut queues = QueueHandles::default();

        queues.set_process_queue(0);

        assert_eq!(queues.ensure_process_queue(), 0);
        assert_eq!(queues.open_count(), 0);
    }
}
