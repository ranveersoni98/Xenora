# Wave 38: Bink seek and volume

Adds two partial experimental native-name registrations, sharing the Wave 28/37
fixture state: BinkGoto and BinkSetVolume. The public desktop interface uses
one-based frame indices and track IDs. Native Scarlett ABI is unverified.
Unflagged seeks update the cursor, invalidate inspected packets and preserve
pause state; active jobs, invalid handles and unsupported flags are rejected.
Volume updates only the existing per-movie gain state (0..32768); this is not
an audio rendering implementation. Both operations require fixture-issued handles.

The remaining native open, decode, asynchronous decode, frame-buffer and sound
provider exports remain missing. Do not equate registration with playback,
import admission, or commercial guest execution. Three unit tests and a synthetic
guest integration test exercise the supported subset.

Public interface evidence:
- https://www.radgametools.com/bnkhist.htm
- https://github.com/TheSuperHackers/bink-sdk-stub/blob/master/bink.h
