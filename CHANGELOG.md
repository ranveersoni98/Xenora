# Changelog

Notable changes are grouped using [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Experimental interfaces may change. Authorized releases should identify their
exact revision and known limitations.

## [Unreleased]

### Added
- `msvcp140.dll` binds the Microsoft x64 narrow stream formatting controls of the pinned public STL `xiosbase`: `ios_base::flags` replaces under the 16-bit format mask, both `setf` overloads merge — the masked form under its mask argument as well — `unsetf` clears, and `precision` with `width` replace the signed stream sizes, each answering the prior value exactly as the public member functions document; narrow `basic_ios<char>::fill` replaces the one-byte fill member, non-ASCII bytes included. The unit-buffered output epilogue is no longer a boundary for `basic_ostream<char>::write`: after the sentry teardown unlocks the buffer, a good unit-buffered stream locks, syncs through the buffer's virtual table and unlocks again, merging `badbit` when sync reports failure. An original compiled guest verifies prior-value answers, mask truncation, negative stream sizes, independent objects, the unitbuf flush integration and an invalid-receiver fault control (#1508).

