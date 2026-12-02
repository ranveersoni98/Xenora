// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent guest-import checks against the public libHttpClient mock ABI:
//! https://github.com/microsoft/libHttpClient/blob/c5007fd9cbdc785518ea6dccc5751b125d451cc1/Include/httpClient/mock.h

mod support;

use support::{Guest, SCRATCH};
use xenora_loader::cpu::ExitReason;

const IMPORTS: &[(&str, &str)] = &[
    ("libHttpClient.GDK.dll", "HCInitialize"),
    ("libHttpClient.GDK.dll", "HCIsInitialized"),
    ("libHttpClient.GDK.dll", "HCCleanupAsync"),
    ("libHttpClient.GDK.dll", "HCMockSetMockMatchedCallback"),
    ("libHttpClient.GDK.dll", "HCMockCallCreate"),
    ("libHttpClient.GDK.dll", "HCMockCallDuplicateHandle"),
    ("libHttpClient.GDK.dll", "HCMockCallCloseHandle"),
    ("libHttpClient.GDK.dll", "HCMockAddMock"),
    ("libHttpClient.GDK.dll", "HCMockRemoveMock"),
    ("libHttpClient.GDK.dll", "HCMockClearMocks"),
    (
        "libHttpClient.GDK.dll",
        "HCMockResponseSetResponseBodyBytes",
    ),
    ("libHttpClient.GDK.dll", "HCMockResponseSetStatusCode"),
    ("libHttpClient.GDK.dll", "HCMockResponseSetNetworkErrorCode"),
    ("libHttpClient.GDK.dll", "HCMockResponseSetHeader"),
    ("libHttpClient.GDK.dll", "HCHttpCallCreate"),
    ("libHttpClient.GDK.dll", "HCHttpCallCloseHandle"),
    ("libHttpClient.GDK.dll", "HCHttpCallRequestSetUrl"),
    (
        "libHttpClient.GDK.dll",
        "HCHttpCallRequestSetRequestBodyBytes",
    ),
    ("libHttpClient.GDK.dll", "HCHttpCallPerformAsync"),
    ("libHttpClient.GDK.dll", "HCHttpCallResponseGetStatusCode"),
    (
        "libHttpClient.GDK.dll",
        "HCHttpCallResponseGetNetworkErrorCode",
    ),
    (
        "libHttpClient.GDK.dll",
        "HCHttpCallResponseGetResponseBodyBytesSize",
    ),
    (
        "libHttpClient.GDK.dll",
        "HCHttpCallResponseGetResponseBodyBytes",
    ),
    ("libHttpClient.GDK.dll", "HCHttpCallResponseGetNumHeaders"),
    ("libHttpClient.GDK.dll", "HCHttpCallResponseGetHeader"),
    ("xgameruntime.dll", "XTaskQueueCreate"),
    ("xgameruntime.dll", "XTaskQueueDispatch"),
    ("xgameruntime.dll", "XAsyncGetStatus"),
];

const OUT: u64 = SCRATCH;
const AUX: u64 = SCRATCH + 8;
const FLAG: u64 = SCRATCH + 16;
const METHOD: u64 = SCRATCH + 0x40;
const URL: u64 = SCRATCH + 0x80;
const BODY: u64 = SCRATCH + 0x180;
const HEADER: u64 = SCRATCH + 0x200;
const VALUE: u64 = SCRATCH + 0x280;
const RESPONSE: u64 = SCRATCH + 0x300;
const BLOCKS: u64 = SCRATCH + 0x400;
const INVALID: u64 = 0x80070057;
const OFFLINE: u64 = 0x800704cf;
const BAD_PTR: u64 = 0x1;
const ENDPOINT: &[u8] = b"http://127.0.0.1:8080/resource\0";

struct Fixture {
    guest: Guest,
    queue: u64,
    next_block: u64,
}

impl Fixture {
    fn new() -> Self {
        // The completion callback writes one to XAsyncBlock.context.
        let callback = vec![0x48, 0x8b, 0x41, 0x08, 0xc7, 0x00, 1, 0, 0, 0, 0xc3];
        let mut guest = Guest::new(IMPORTS, &[callback]);
        assert_eq!(guest.call("HCInitialize", &[0]), 0);
        assert_eq!(guest.call("XTaskQueueCreate", &[0, 0, OUT]), 0);
        let queue = guest.u64_at(OUT);
        Self {
            guest,
            queue,
            next_block: BLOCKS,
        }
    }

    fn mock(&mut self, status: u64) -> u64 {
        assert_eq!(self.guest.call("HCMockCallCreate", &[OUT]), 0);
        let handle = self.guest.u64_at(OUT);
        assert_ne!(handle, 0);
        assert_eq!(
            self.guest
                .call("HCMockResponseSetStatusCode", &[handle, status]),
            0
        );
        handle
    }

    fn filter(&mut self, handle: u64, method: &[u8], url: &[u8], body: &[u8]) {
        self.guest.memory.write_bytes(METHOD, method).unwrap();
        self.guest.memory.write_bytes(URL, url).unwrap();
        self.guest.memory.write_bytes(BODY, body).unwrap();
        let body_ptr = if body.is_empty() { 0 } else { BODY };
        assert_eq!(
            self.guest.call(
                "HCMockAddMock",
                &[handle, METHOD, URL, body_ptr, body.len() as u64]
            ),
            0
        );
    }

    fn request(&mut self, method: &[u8], url: &[u8], body: &[u8]) -> u64 {
        assert_eq!(self.guest.call("HCHttpCallCreate", &[OUT]), 0);
        let handle = self.guest.u64_at(OUT);
        self.guest.memory.write_bytes(METHOD, method).unwrap();
        self.guest.memory.write_bytes(URL, url).unwrap();
        assert_eq!(
            self.guest
                .call("HCHttpCallRequestSetUrl", &[handle, METHOD, URL]),
            0
        );
        if !body.is_empty() {
            self.guest.memory.write_bytes(BODY, body).unwrap();
            assert_eq!(
                self.guest.call(
                    "HCHttpCallRequestSetRequestBodyBytes",
                    &[handle, BODY, body.len() as u64]
                ),
                0
            );
        }
        handle
    }

    fn async_block(&mut self) -> u64 {
        let block = self.next_block;
        self.next_block += 64;
        assert!(block + 56 <= SCRATCH + support::SCRATCH_LEN);
        self.guest.memory.write_bytes(block, &[0; 56]).unwrap();
        self.guest.memory.write_u64(block, self.queue).unwrap();
        self.guest.memory.write_u64(block + 8, FLAG).unwrap();
        self.guest
            .memory
            .write_u64(block + 16, support::routine(0))
            .unwrap();
        self.guest.memory.write_u32(FLAG, 0).unwrap();
        block
    }

    fn perform(&mut self, handle: u64, status: u64) {
        let block = self.async_block();
        assert_eq!(
            self.guest.call("HCHttpCallPerformAsync", &[handle, block]),
            0
        );
        self.check_completion(block, status);
    }

    fn check_completion(&mut self, block: u64, status: u64) {
        assert_eq!(self.guest.call("XAsyncGetStatus", &[block, 0]), status);
        assert_eq!(self.guest.u32_at(FLAG), 0);
        assert_eq!(
            self.guest.call("XTaskQueueDispatch", &[self.queue, 1, 0]),
            1
        );
        assert_eq!(self.guest.u32_at(FLAG), 1);
        assert_eq!(
            self.guest.call("XTaskQueueDispatch", &[self.queue, 1, 0]),
            0
        );
    }

    fn status(&mut self, handle: u64) -> u32 {
        assert_eq!(
            self.guest
                .call("HCHttpCallResponseGetStatusCode", &[handle, OUT]),
            0
        );
        self.guest.u32_at(OUT)
    }

    fn network_error(&mut self, handle: u64) -> (u32, u32) {
        assert_eq!(
            self.guest
                .call("HCHttpCallResponseGetNetworkErrorCode", &[handle, OUT, AUX]),
            0
        );
        (self.guest.u32_at(OUT), self.guest.u32_at(AUX))
    }

    fn expect(
        &mut self,
        method: &[u8],
        url: &[u8],
        body: &[u8],
        completion: u64,
        response_status: u32,
    ) {
        let handle = self.request(method, url, body);
        self.perform(handle, completion);
        assert_eq!(self.status(handle), response_status);
        if completion == OFFLINE {
            assert_eq!(self.network_error(handle).0, OFFLINE as u32);
        }
        assert_eq!(self.guest.call("HCHttpCallCloseHandle", &[handle]), 0);
    }
}

#[test]
fn mock_handle_lifetime_and_owned_response_fields() {
    let mut f = Fixture::new();
    let mock = f.mock(429);
    let duplicate = f.guest.call("HCMockCallDuplicateHandle", &[mock]);
    assert_ne!(duplicate, 0);
    assert_eq!(f.guest.call("HCMockCallCloseHandle", &[duplicate]), 0);
    f.guest.memory.write_bytes(BODY, b"a\0\xffz").unwrap();
    assert_eq!(
        f.guest
            .call("HCMockResponseSetResponseBodyBytes", &[mock, BODY, 4]),
        0
    );
    assert_eq!(
        f.guest
            .call("HCMockResponseSetNetworkErrorCode", &[mock, 0x80004005, 73]),
        0
    );
    f.guest.memory.write_bytes(HEADER, b"X-Fixture\0").unwrap();
    f.guest.memory.write_bytes(VALUE, b"sample\0").unwrap();
    assert_eq!(
        f.guest
            .call("HCMockResponseSetHeader", &[mock, HEADER, VALUE]),
        0
    );
    f.filter(mock, b"POST\0", ENDPOINT, b"req\0x");
    // Guest buffers are reused after registration; copied data survives.
    f.guest.memory.write_bytes(BODY, &[0; 5]).unwrap();
    f.guest.memory.write_bytes(VALUE, &[0; 7]).unwrap();
    let request = f.request(b"POST\0", ENDPOINT, b"req\0x");
    f.perform(request, 0);
    assert_eq!(f.guest.call("HCMockRemoveMock", &[mock]), 0);
    assert_eq!(f.guest.call("HCMockCallCloseHandle", &[mock]), 0);
    assert_eq!(f.status(request), 429);
    assert_eq!(f.network_error(request), (0x80004005, 73));
    assert_eq!(
        f.guest.call(
            "HCHttpCallResponseGetResponseBodyBytesSize",
            &[request, OUT]
        ),
        0
    );
    assert_eq!(f.guest.u64_at(OUT), 4);
    assert_eq!(
        f.guest.call(
            "HCHttpCallResponseGetResponseBodyBytes",
            &[request, 4, RESPONSE, AUX]
        ),
        0
    );
    assert_eq!(f.guest.u64_at(AUX), 4);
    let mut bytes = [0; 4];
    f.guest.memory.read_bytes(RESPONSE, &mut bytes).unwrap();
    assert_eq!(&bytes, b"a\0\xffz");
    assert_eq!(
        f.guest
            .call("HCHttpCallResponseGetNumHeaders", &[request, OUT]),
        0
    );
    assert_eq!(f.guest.u32_at(OUT), 1);
    f.guest.memory.write_bytes(HEADER, b"x-fixture\0").unwrap();
    assert_eq!(
        f.guest
            .call("HCHttpCallResponseGetHeader", &[request, HEADER, OUT]),
        0
    );
    let value = f.guest.u64_at(OUT);
    let mut bytes = [0; 7];
    f.guest.memory.read_bytes(value, &mut bytes).unwrap();
    assert_eq!(&bytes, b"sample\0");
    assert_eq!(f.guest.call("HCHttpCallCloseHandle", &[request]), 0);
    f.expect(b"POST\0", ENDPOINT, b"req\0x", OFFLINE, 0);
}

#[test]
fn matching_filters_and_order_survive_rejected_async_submission() {
    let mut f = Fixture::new();
    let first = f.mock(201);
    let second = f.mock(202);
    let last = f.mock(203);
    for mock in [first, second, last] {
        f.filter(mock, b"POST\0", ENDPOINT, b"r\0q");
    }
    f.expect(b"GET\0", ENDPOINT, b"r\0q", OFFLINE, 0);
    f.expect(
        b"POST\0",
        b"http://127.0.0.1:8080/other\0",
        b"r\0q",
        OFFLINE,
        0,
    );
    f.expect(b"POST\0", ENDPOINT, b"r\0x", OFFLINE, 0);
    f.expect(b"POST\0", ENDPOINT, b"r\0", OFFLINE, 0);
    let request = f.request(b"POST\0", ENDPOINT, b"r\0q");
    assert!(matches!(
        f.guest.fails("HCHttpCallPerformAsync", &[request, BAD_PTR]),
        ExitReason::MemoryFault(_)
    ));
    let rejected_block = f.next_block;
    f.next_block += 64;
    f.guest
        .memory
        .write_bytes(rejected_block, &[0; 56])
        .unwrap();
    f.guest.memory.write_u64(rejected_block, BAD_PTR).unwrap();
    assert_ne!(
        f.guest
            .call("HCHttpCallPerformAsync", &[request, rejected_block]),
        0
    );
    f.perform(request, 0);
    assert_eq!(f.status(request), 201);
    assert_eq!(f.guest.call("HCHttpCallCloseHandle", &[request]), 0);
    for status in [202, 203, 203] {
        f.expect(b"POST\0", ENDPOINT, b"r\0q", 0, status);
    }
    assert_eq!(f.guest.call("HCMockClearMocks", &[]), 0);
    for mock in [first, second, last] {
        assert_eq!(f.guest.call("HCMockCallCloseHandle", &[mock]), 0);
    }
    f.expect(b"POST\0", ENDPOINT, b"r\0q", OFFLINE, 0);
}

#[test]
fn body_optional_and_wildcard_still_respect_offline_network_boundary() {
    let mut f = Fixture::new();
    let url_only = f.mock(207);
    f.filter(url_only, b"GET\0", ENDPOINT, b"");
    f.expect(b"GET\0", ENDPOINT, b"", 0, 207);
    f.expect(b"GET\0", ENDPOINT, b"anything", 0, 207);
    f.expect(b"POST\0", ENDPOINT, b"", OFFLINE, 0);
    assert_eq!(f.guest.call("HCMockRemoveMock", &[url_only]), 0);
    assert_eq!(f.guest.call("HCMockCallCloseHandle", &[url_only]), 0);
    let wildcard = f.mock(204);
    assert_eq!(f.guest.call("HCMockAddMock", &[wildcard, 0, 0, 0, 0]), 0);
    f.expect(b"GET\0", ENDPOINT, b"", 0, 204);
    f.expect(b"POST\0", b"http://localhost:8080/other\0", b"x", 0, 204);
    f.expect(
        b"GET\0",
        b"http://example.invalid/resource\0",
        b"",
        OFFLINE,
        0,
    );
    f.expect(b"GET\0", b"https://127.0.0.1/resource\0", b"", OFFLINE, 0);
    f.expect(
        b"GET\0",
        b"http://localhost.example.invalid/resource\0",
        b"",
        OFFLINE,
        0,
    );
    assert_eq!(f.guest.call("HCMockClearMocks", &[]), 0);
    assert_eq!(f.guest.call("HCMockCallCloseHandle", &[wildcard]), 0);
    f.expect(b"GET\0", ENDPOINT, b"", OFFLINE, 0);
}

#[test]
fn malformed_mock_arguments_do_not_register_or_destroy_a_valid_mock() {
    let mut f = Fixture::new();
    let mock = f.mock(209);
    assert_eq!(f.guest.call("HCMockRemoveMock", &[mock]), 0x80004005);
    f.guest.memory.write_bytes(METHOD, b"GET\0").unwrap();
    f.guest.memory.write_bytes(URL, ENDPOINT).unwrap();
    f.guest.memory.write_bytes(HEADER, b"X-Fixture\0").unwrap();
    f.guest.memory.write_bytes(VALUE, b"\xff\0").unwrap();
    assert_eq!(
        f.guest
            .call("HCMockResponseSetHeader", &[mock, HEADER, VALUE]),
        INVALID
    );
    f.guest.memory.write_bytes(VALUE, b"valid\0").unwrap();
    assert_eq!(f.guest.call("HCMockCallCreate", &[0]), INVALID);
    assert!(matches!(
        f.guest.fails("HCMockCallCreate", &[BAD_PTR]),
        ExitReason::MemoryFault(_)
    ));
    assert_eq!(f.guest.call("HCMockCallDuplicateHandle", &[0]), 0);
    assert_ne!(f.guest.call("HCMockCallCloseHandle", &[0]), 0);
    assert_ne!(f.guest.call("HCMockRemoveMock", &[0]), 0);
    assert_ne!(f.guest.call("HCMockResponseSetStatusCode", &[0, 200]), 0);
    assert_ne!(
        f.guest
            .call("HCMockResponseSetResponseBodyBytes", &[mock, 0, 1]),
        0
    );
    assert!(matches!(
        f.guest
            .fails("HCMockResponseSetResponseBodyBytes", &[mock, BAD_PTR, 3]),
        ExitReason::MemoryFault(_)
    ));
    assert_ne!(
        f.guest.call(
            "HCMockResponseSetResponseBodyBytes",
            &[mock, BODY, u32::MAX as u64]
        ),
        0
    );
    assert!(matches!(
        f.guest
            .fails("HCMockResponseSetHeader", &[mock, BAD_PTR, VALUE]),
        ExitReason::MemoryFault(_)
    ));
    assert!(matches!(
        f.guest.fails("HCMockAddMock", &[mock, BAD_PTR, URL, 0, 0]),
        ExitReason::MemoryFault(_)
    ));
    assert!(matches!(
        f.guest
            .fails("HCMockAddMock", &[mock, METHOD, BAD_PTR, 0, 0]),
        ExitReason::MemoryFault(_)
    ));
    assert_ne!(f.guest.call("HCMockAddMock", &[mock, 0, 0, 0, 1]), 0);
    assert_ne!(
        f.guest
            .call("HCMockAddMock", &[mock, 0, 0, BODY, u32::MAX as u64]),
        0
    );
    assert_ne!(f.guest.call("HCMockAddMock", &[0, 0, 0, 0, 0]), 0);
    f.expect(b"GET\0", ENDPOINT, b"", OFFLINE, 0);
    f.filter(mock, b"GET\0", ENDPOINT, b"");
    f.expect(b"GET\0", ENDPOINT, b"", 0, 209);
    assert_eq!(f.guest.call("HCMockRemoveMock", &[mock]), 0);
    assert_eq!(f.guest.call("HCMockCallCloseHandle", &[mock]), 0);
    assert_eq!(f.guest.call("HCMockCallDuplicateHandle", &[mock]), 0);
    assert_ne!(f.guest.call("HCMockCallCloseHandle", &[mock]), 0);
    assert_ne!(f.guest.call("HCMockResponseSetStatusCode", &[mock, 200]), 0);
}

#[test]
fn cleanup_requires_all_mocks_to_be_removed_and_closed() {
    let mut f = Fixture::new();
    let mock = f.mock(200);
    let second = f.mock(204);
    let block = f.async_block();
    assert_eq!(f.guest.call("HCCleanupAsync", &[block]), 0x80004005);
    assert_eq!(f.guest.call("HCIsInitialized", &[]), 1);
    f.filter(mock, b"GET\0", ENDPOINT, b"");
    f.filter(second, b"POST\0", ENDPOINT, b"");
    // The documented sequence removes the registration before the final close.
    assert_ne!(f.guest.call("HCMockCallCloseHandle", &[mock]), 0);
    f.expect(b"GET\0", ENDPOINT, b"", 0, 200);
    assert_eq!(f.guest.call("HCMockRemoveMock", &[mock]), 0);
    assert_eq!(f.guest.call("HCMockCallCloseHandle", &[mock]), 0);
    assert_eq!(f.guest.call("HCMockClearMocks", &[]), 0);
    assert_eq!(f.guest.call("HCCleanupAsync", &[block]), 0x80004005);
    assert_eq!(f.guest.call("HCMockCallCloseHandle", &[second]), 0);
    f.guest.memory.write_u32(FLAG, 0).unwrap();
    assert_eq!(f.guest.call("HCCleanupAsync", &[block]), 0);
    f.check_completion(block, 0);
    assert_eq!(f.guest.call("HCIsInitialized", &[]), 0);
}

#[test]
fn matched_callbacks_are_explicitly_bounded() {
    let mut f = Fixture::new();
    let mock = f.mock(200);
    assert_eq!(
        f.guest.call(
            "HCMockSetMockMatchedCallback",
            &[mock, support::routine(0), FLAG]
        ),
        0x80004001
    );
    assert_eq!(
        f.guest.call("HCMockSetMockMatchedCallback", &[mock, 0, 0]),
        INVALID
    );
    f.filter(mock, b"GET\0", ENDPOINT, b"");
    f.expect(b"GET\0", ENDPOINT, b"", 0, 200);
    assert_eq!(f.guest.call("HCMockRemoveMock", &[mock]), 0);
    assert_eq!(f.guest.call("HCMockCallCloseHandle", &[mock]), 0);
}
