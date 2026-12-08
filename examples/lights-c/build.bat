@rem Run this in an "x64 Native Tools Command Prompt for VS".
cl /nologo /W3 /O2 /LD /I "%~dp0..\..\include" "%~dp0lights.c" /Fe:lights.dll
