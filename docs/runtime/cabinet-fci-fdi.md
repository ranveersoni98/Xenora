# cabinet.dll FCI and FDI with guest callbacks

`cabinet.dll` has two callback-driven interfaces. The File Compression Interface
(FCI) builds a cabinet; the File Decompression Interface (FDI) reads one. In
both, the caller supplies the allocator and file-I/O routines (and, for FDI, a
notification routine), and the library does all of its reading, writing and
reporting by calling them. Xenora now calls those guest routines for real. This
page describes the behavior, the structure layouts it relies on, its limits and
what was and was not checked. The Compression API and the older bounded reader
are in [cabinet.dll compression and Cabinet archives](cabinet-compress.md); the
codecs are in [Compression codecs](compression-codecs.md).

## Services

| Service | Behavior |
| --- | --- |
| `FDICreate` | Takes the guest allocator, free and five file routines, the CPU selector (-1 to 1) and an `ERF`. The handle is the block the guest allocator returned. All seven routines null selects the older bounded reader of the synthetic drive, which calls no guest routine. A mixture of null and non-null routines fails with `ERROR_INVALID_PARAMETER`. |
| `FDIIsCabinet` | Reads the header through the guest `read` and `seek` routines, writes a full 24-byte `FDICABINETINFO` and fails with `FDIERROR_NOT_A_CABINET` for anything else. |
| `FDICopy` | Opens the cabinet through the guest `open` routine, then for each file calls `pfnNotify` with `fdintCABINET_INFO` (once), `fdintCOPY_FILE` and `fdintCLOSE_FILE_INFO`. The `fdintCOPY_FILE` return value is a file handle to write into, 0 to skip the file or -1 to abort. File bytes are written through the guest `write` routine. Folders with no compression, MSZIP or LZX are decoded. |
| `FDIDestroy` | Gives the context block back through the guest free routine. |
| `FCICreate` | Takes the `ERF`, the file-placed, allocator, free, open, read, write, close, seek, delete and temporary-file routines, a `CCAB` and a context value. The handle is the block the guest allocator returned. |
| `FCIAddFile` | Reads the source through the caller's get-open-info, read and close routines, or from the synthetic drive when get-open-info is null. Compresses with none or MSZIP. The file joins the current folder; its attributes get the executable bit when `fExecute` is set. |
| `FCIFlushFolder` | Compresses the open folder and parks the result in a temporary file the guest names (`pfnfcigtf`) and writes through its own routines. |
| `FCIFlushCabinet` | Flushes any open folder, reads the parked folders back through the guest, builds the cabinet, writes it to `szCabPath` + `szCab` through the guest, calls the file-placed routine for each file, reports status 2 and deletes the temporary files. With `fGetNextCab` set it also calls the next-cabinet routine. |
| `FCIDestroy` | Deletes any temporary file still parked and gives the context block back. |

Everything runs as a state machine over the loader's callback-task machinery, so
a guest routine may itself call other services, be preempted at any scheduler
quantum and run on either the ARM64 translator or the x86-64 interpreter.
Arguments past the fourth travel on the stack as the Win64 convention requires.

## Structure layouts

The layouts come from the public `fdi.h` and `fci.h` declarations as the author
understands them for 64-bit Windows (natural alignment, no packing). They were
**not** compiled against the Windows SDK and no Windows or Xbox implementation
was available to compare with, so the loader and the witness share one reading.
The witness checks the same offsets with `_Static_assert`.

| Structure | Size | Fields the services use |
| --- | --- | --- |
| `ERF` | 12 | `erfOper` 0, `erfType` 4, `fError` 8 |
| `CCAB` | 804 | `cb` 0, `cbFolderThresh` 4, reserve sizes 8, 12 and 16, `iCab` 20, `setID` 32, `szCab` 290, `szCabPath` 546 |
| `FDICABINETINFO` | 24 | `cbCabinet` 0, `cFolders` 4, `cFiles` 6, `setID` 8, `iCabinet` 10, `fReserve` 12, `hasprev` 16, `hasnext` 20 |
| `FDINOTIFICATION` | 64 | `cb` 0, `psz1` 8, `psz2` 16, `psz3` 24, `pv` 32, `hf` 40, `date` 48, `time` 50, `attribs` 52, `setID` 54, `iCabinet` 56, `iFolder` 58, `fdie` 60 |

The file-I/O routines receive the C runtime open flags (`0x8000` for read,
`0x8302` for create, truncate and read-write) and mode `0x180`.

## Limits

- Cabinets are never split. `FCICreate` refuses a `CCAB.iCab` above 1 (a later
  member of a set) with `ERROR_NOT_SUPPORTED` and `FCIERR_CAB_FORMAT_LIMIT`, and
  every cabinet is written as cabinet 0 of a set of one. A cabinet larger than
  `CCAB.cb` is refused, not split. The next-cabinet routine is accepted and only
  called when `FCIFlushCabinet` is asked for it.
- No reserved header, folder or data bytes (`FCIERR_CAB_FORMAT_LIMIT`).
- FCI compresses with none or MSZIP only; LZX and Quantum requests fail with
  `FCIERR_BAD_COMPR_TYPE`. FDI decodes none, MSZIP and LZX and fails Quantum
  with `FDIERROR_BAD_COMPR_TYPE`.
- At most 64 folders and 1024 files per cabinet, names of at most 255 bytes.
- `FDICopy` accepts the decrypt routine and never calls it, because encrypted
  cabinets are not read. A cabinet that declares a previous or next cabinet,
  or holds more than 64 folders or 1024 files, fails with `ERROR_NOT_SUPPORTED`;
  the `ERF` then reports `FDIERROR_BAD_COMPR_TYPE`, the nearest code, which is
  not claimed to match what Windows reports. `FDIIsCabinet` still describes such
  a cabinet truthfully through `hasprev`, `hasnext` and `fReserve`.
- `FDITruncateCabinet` and `FDIGetCabinetInfo` are not registered. The
  temporary-file names the guest receives are the guest's own business: the
  services only ask for one through `pfnfcigtf`.
- The order in which Windows calls the status, file-placed and temporary-file
  routines is not claimed; only that each is called with the documented
  arguments.

## Evidence

The original PE32+ witness in `fixtures/pe/cabinet-fci-fdi/` implements every
FCI and FDI callback over in-memory files. It builds a three-file cabinet in two
folders (a small text file, a 48,000-byte repetitive text file that needs two
MSZIP blocks, and a 6,000-byte pseudo-random binary file), checks the file-placed
records, the status counts and the cabinet header, identifies the cabinet with
`FDIIsCabinet`, extracts it with `FDICopy`, compares every extracted file byte
for byte, and exercises the skip, abort, missing-cabinet and not-a-cabinet
paths. A second cabinet takes its source from the synthetic drive. The same
image repeats a Compression API round trip for MSZIP, XPRESS, XPRESS_HUFF and
LZMS as a regression. It passes locally under the ARM64 translator at scheduler
quanta 1 and 64 and under the x86-64 interpreter (`cargo test --locked -p
xenora-loader --test guest_cabinet_fci_fdi`).

Two checks do not rely on the witness agreeing with the services:

- The guest saves the cabinets it built to the synthetic drive. The harness
  regenerates the file contents with its own implementation of the generator,
  parses the cabinets with `xenora-compress` and compares names, sizes, folder
  indices, attributes, DOS date and time and bytes.
- An ignored test has libarchive (`bsdtar` 3.5.3) extract those cabinets and
  compares the bytes (`cargo test --locked -p xenora-loader --test
  guest_cabinet_fci_fdi -- --ignored`). It already found one defect: the header's
  cabinet number was copied from `CCAB.iCab`, and libarchive refuses any nonzero
  number as a multi-volume cabinet.

Mutation controls confirm the witness can fail: flipping one extracted byte ends
the guest with status 145 and flipping one byte of the compressed cabinet ends
it with status 140.

This is a synthetic witness on one machine. It is not agreement with Windows or
an Xbox, not a game run and not independent maintainer acceptance.

## Research tasks

- Compile the witness against the public Windows SDK headers to confirm the
  layouts above, if the SDK can be used under the project's clean-room rules.
- Establish whether Windows writes `CCAB.iCab` or `iCab - 1` into the header and
  which of 0 or 1 callers conventionally pass for the first cabinet.
- Find a public, authorized Microsoft-produced cabinet with LZX folders to
  decode.
