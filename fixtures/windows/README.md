# Gaming Services COM activation witness

`gaming-services-com-probe.c` is an independently authored Windows caller. It
checks the two class and interface pairs observed in a Xenora runtime trace.
It uses only documented COM activation and `IUnknown` methods. It does not
invoke private interface methods, authenticate, inspect licenses, or run a game.

From an **x64 Native Tools Command Prompt for VS** on the Windows PC, in this
directory:

```bat
cl /nologo /W4 /WX /TC /Fe:gaming-services-com-probe.exe gaming-services-com-probe.c ole32.lib uuid.lib
gaming-services-com-probe.exe > gaming-services-com-probe.txt
type gaming-services-com-probe.txt
```

To record whether the separate Windows service package is installed, run this
in PowerShell:

```powershell
Get-AppxPackage Microsoft.GamingServices | Select-Object Name,Version,Status
```

The probe reports class-factory lookup, direct activation, and standard
`IUnknown` acquisition separately. An activation failure is a valid result;
do not infer private method behavior from a successful activation. Share the
text output, the package version, and the Windows version (`winver`) for
comparison. Do not share account tokens or private game files.
