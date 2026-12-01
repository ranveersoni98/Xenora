# Wave 49: bounded demand-backed guest memory

The software model accepts one additional observed five-argument XMemVirtualAlloc
mode: null requested address, 2 MiB-aligned nonzero length, allocation word
`0x20003000`, attribute/protection words `0x183` and `0x22004`. This is an
experimental read/write CPU-memory interpretation, not a verified Xbox ABI.
The original reservation-only paths remain unchanged. The backing is a private
page dictionary: absent pages read zero, nonzero writes materialize 4 KiB pages,
and complete zero-page writes reclaim them. Guest clones copy only materialized
pages. Guest permission, overlap and range checks remain authoritative. Committed
logical bytes are capped separately at 2 GiB total and 16 mappings; if all bytes
are touched they may consume up to that cap plus page metadata in host storage.
No claim is made about GPU coherency, real physical page identity, large hardware
pages, graphics resources, cache flags, or native free behavior. The existing
private ReleaseSparseReservation fixture also accepts exact committed bases.
Unknown combinations still refuse rather than silently claiming success.

Public corroboration: https://github.com/R0Y00/Xbox2Windows/issues/870 . This
community report is not an official SDK specification. Independently authored
regressions verify software-model behavior, not commercial compatibility.
