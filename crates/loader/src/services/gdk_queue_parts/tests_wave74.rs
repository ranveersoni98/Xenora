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

    /// The change-event callback invocation carries the documented
    /// `(context, local id, event)` plus its delivery tag in the unused
    /// fourth word, and cancel removes exactly the tagged invocation.
    #[test]
    fn wave74_user_change_invocations_cancel_by_tag() {
        let mut queues = QueueHandles::default();
        let queue = queues.ensure_process_queue();
        assert_ne!(queue, 0);
        queues
            .schedule_user_change(queue, 0x5000, 0xabc, 1, 0, 7)
            .unwrap();
        queues
            .schedule_user_change(queue, 0x5000, 0xabc, 1, 0, 8)
            .unwrap();
        let port = queues.queues[&queue].ports[1];
        assert_eq!(queues.pending[&port].len(), 2);
        assert_eq!(queues.pending[&port][0].invoke_args, Some([0xabc, 1, 0, 7]));
        assert_eq!(queues.pending[&port][0].callback.entry, 0x5000);

        assert_eq!(queues.cancel_user_change(0x5000, 7), 1);
        assert_eq!(queues.pending[&port].len(), 1);
        assert_eq!(queues.pending[&port][0].invoke_args, Some([0xabc, 1, 0, 8]));
        assert_eq!(queues.cancel_user_change(0x5000, 7), 0);
        assert_eq!(queues.cancel_user_change(0x5000, 8), 1);
        assert!(queues.pending[&port].is_empty());
    }
}
