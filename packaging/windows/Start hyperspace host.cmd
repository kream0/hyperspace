@echo off
setlocal EnableExtensions DisableDelayedExpansion
rem Start hyperspace host.cmd: starts hyperspace-host.exe from this folder.
rem  - Asks Windows for administrator rights (if Windows asks, someone at the PC
rem    answers Yes), so that, by Windows' rules, the remote mouse and keyboard also
rem    reach windows that run as administrator. If that is refused, the host starts
rem    in this window without them. Without Windows PowerShell, it starts in this
rem    window as it is, and host.log is not written.
rem  - Shows the host's lines in this window and copies them to host.log next to this
rem    file, with the pairing string masked: the full string stays in pairing.txt in
rem    the host's settings folder. The previous run's log becomes host-previous.log;
rem    while another program or another launcher holds host.log or host-previous.log,
rem    this run's lines show in this window only and both logs are kept (should the
rem    last run's log end up under another name, the window names that file).
rem  - Closing the window stops the host, which still says goodbye to its client.
rem  - Ends with the host's exit code when Windows PowerShell is missing or does not
rem    run, and with 1 when hyperspace-host.exe is not next to this file. Otherwise it
rem    ends with 0, also once it has handed the host to an administrator window: this
rem    file waits for a key at the end, so it is not meant for scripts.
rem Arguments go to hyperspace-host.exe, also across the elevation step. Limits:
rem  - put an argument in double quotes when it holds a space, an ampersand, a pipe,
rem    an angle bracket or a caret; an argument cannot hold a double quote itself, a
rem    quoted argument cannot end with a backslash, and percent signs may be read as
rem    variable names;
rem  - the path of this file's folder cannot hold a variable name between two percent
rem    signs, such as a%PATH%b: the elevation step starts this file again through
rem    cmd.exe, which reads that path a second time and puts the variable's value in
rem    its place (a double-click on this file in such a folder may fail too; untested);
rem  - a relative path is taken from this folder, not from where the command was typed;
rem  - after elevation the host keeps the settings folder of the account that started
rem    this file (it is passed as --config-dir), unless the arguments name one;
rem  - /hs-elevated is this file's own marker, not a host argument.
rem The end of this file, from the marker line on, is Windows PowerShell code that
rem the lines below run; nothing after the marker runs as a batch command.

set "HS_SELF=%~f0"
set "HS_DIR=%~dp0"
set "HS_TITLE=hyperspace host - close this window to stop it"
title %HS_TITLE%
cd /d "%HS_DIR%"
if not exist "%HS_DIR%hyperspace-host.exe" goto noexe
set "HS_PS=%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe"
set HS_PSRUN="%HS_PS%" -NoLogo -NoProfile -NonInteractive -InputFormat None -Command "$t=[IO.File]::ReadAllText($env:HS_SELF); & ([ScriptBlock]::Create($t.Substring($t.LastIndexOf('#'+'HS-PS', [StringComparison]::Ordinal))))"
set HS_ARGS=%*
set "HS_CFG="
if defined APPDATA set "HS_CFG=%APPDATA%\hyperspace"
set "HS_ELEV="
if /i "%~1"=="/hs-elevated" goto unmark

:checkps
set "HS_WHY=Windows PowerShell is not on this PC"
if not exist "%HS_PS%" goto plain
set "HS_WHY=Windows PowerShell does not run here (it may be blocked)"
%HS_PSRUN% check >nul 2>&1 || goto plain
if defined HS_ELEV goto run
"%SystemRoot%\System32\fltmc.exe" >nul 2>&1 && goto run
echo Asking Windows for administrator rights: if Windows asks, someone at this PC answers Yes.
%HS_PSRUN% elevate || goto refused
echo The host now runs in the new administrator window, not in this one.
"%SystemRoot%\System32\timeout.exe" /t 3 /nobreak >nul 2>&1
exit /b 0

:unmark
set "HS_ELEV=1"
set HS_ARGS=%HS_ARGS:*/hs-elevated=%
goto checkps

:refused
echo Windows gave no administrator rights: the host starts in this window without them.

:run
title %HS_TITLE%
"%HS_DIR%hyperspace-host.exe" %HS_ARGS% 2>&1 | %HS_PSRUN% tee | %HS_PSRUN% show
set "HS_RC=0"
goto stopped

:plain
echo %HS_WHY%, so the host starts in this window without host.log.
"%HS_DIR%hyperspace-host.exe" %HS_ARGS%
set "HS_RC=%errorlevel%"

:stopped
echo The host has stopped. Press a key to close this window.
pause >nul
exit /b %HS_RC%

:noexe
echo hyperspace-host.exe is not in this folder. Keep this file next to it, as in the zip.
pause
exit /b 1

#HS-PS
# Windows PowerShell part of this launcher. The batch lines above run it with one word:
#   check         exits 0, to show that Windows PowerShell runs here
#   elevate       starts this launcher again with administrator rights; exits 1 if refused
#   elevate-args  prints the command line that elevate gives cmd.exe (for the CI test)
#   tee           copies the host's lines to the window and to host.log, pairing string masked
#   show          writes the tee's lines in this window
# Values come from the batch part through environment variables: HS_SELF (this file),
# HS_ARGS (the arguments), HS_CFG (the settings folder to keep) and HS_TITLE.
param($mode)
$ErrorActionPreference = 'Stop'
$hsUtf8 = New-Object System.Text.UTF8Encoding $false
$hsCrLf = [string][char]13 + [char]10
$st = @{ out = $null; log = $null }

function Get-HsElevateArgs {
    $q = [string][char]34
    $a = '/d /s /c ' + $q + $q + $env:HS_SELF + $q + ' /hs-elevated'
    # The account that answers Yes may not be the one that started this file: the
    # elevated host keeps the latter's settings, unless the arguments name a folder.
    if ($env:HS_CFG -and ($env:HS_ARGS -notmatch '(^|[\s"])--config-dir([\s"]|$)')) {
        $a = $a + ' --config-dir ' + $q + $env:HS_CFG + $q
    }
    if ($env:HS_ARGS) { $a = $a + ' ' + $env:HS_ARGS.Trim() }
    $a + $q
}

# Why an error happened, for the end of a window line: the code, then the text, both
# from the innermost exception, such as 0x80070020 The process cannot access the file
# because it is being used by another process. The text is in the language of Windows,
# so the line's English sentences all come before it: it never splits one in two.
function Get-HsReason($err) {
    $e = $err.Exception
    while ($e.InnerException) { $e = $e.InnerException }
    $m = ([string]$e.Message -replace '[\r\n]+', ' ').Trim()
    if ($m -and -not $m.EndsWith('.')) { $m = $m + '.' }
    (('0x{0:X8}' -f $e.HResult) + ' ' + $m).TrimEnd()
}

# One line to the window (through the show process); stops trying once that fails.
function Write-HsWindow($text) {
    if ($st.out) {
        try {
            $b = $hsUtf8.GetBytes($text + $hsCrLf)
            $st.out.Write($b, 0, $b.Length)
            $st.out.Flush()
        } catch { $st.out = $null }
    }
}

if ($mode -eq 'check') { [Environment]::Exit(0) }

if ($mode -eq 'elevate-args') {
    [Console]::Out.Write((Get-HsElevateArgs))
    [Environment]::Exit(0)
}

if ($mode -eq 'elevate') {
    try {
        $null = Start-Process -FilePath ($env:SystemRoot + '\System32\cmd.exe') -ArgumentList (Get-HsElevateArgs) -Verb RunAs
    } catch { [Environment]::Exit(1) }
    [Environment]::Exit(0)
}

if ($mode -eq 'tee') {
    $in = [Console]::OpenStandardInput()
    $st.out = [Console]::OpenStandardOutput()
    try { [Console]::Title = $env:HS_TITLE } catch {}
    # Leave the console. Closing the window then does not end this process, and the
    # host, which writes its last lines while it says goodbye to its client, still has
    # a reader for them: a host whose output pipe breaks stops before that goodbye.
    try {
        $asm = [AppDomain]::CurrentDomain.DefineDynamicAssembly((New-Object Reflection.AssemblyName 'HsTee'), [Reflection.Emit.AssemblyBuilderAccess]::Run)
        $tb = $asm.DefineDynamicModule('HsTee').DefineType('HsTeeNative', 'Public,Class')
        $fc = $tb.DefinePInvokeMethod('FreeConsole', 'kernel32.dll', [Reflection.MethodAttributes]'Public,Static,PinvokeImpl', [Reflection.CallingConventions]::Standard, [bool], [Type[]]@(), [Runtime.InteropServices.CallingConvention]::Winapi, [Runtime.InteropServices.CharSet]::Auto)
        $fc.SetImplementationFlags([Reflection.MethodImplAttributes]::PreserveSig)
        $native = $tb.CreateType()
        $null = $native::FreeConsole()
    } catch {}

    $dir = [IO.Path]::GetDirectoryName($env:HS_SELF)
    $logPath = [IO.Path]::Combine($dir, 'host.log')
    $prevPath = [IO.Path]::Combine($dir, 'host-previous.log')
    # The last run's host.log becomes host-previous.log. It moves to a temporary name
    # first, and host-previous.log is replaced only once that has worked: a host.log or
    # host-previous.log held by another program, or by another launcher in this
    # folder, leaves both files as they are, and this run writes no host.log. The
    # temporary name is new each time, so a file a crash left behind never blocks a
    # later run. Should the move back fail too, the last run's log keeps that name,
    # and the window says so.
    $why = $null
    $kept = $null
    if ([IO.File]::Exists($logPath)) {
        $tmpPath = [IO.Path]::Combine($dir, 'host-rotating-' + [Guid]::NewGuid().ToString('N') + '.log')
        try {
            [IO.File]::Move($logPath, $tmpPath)
            try {
                [IO.File]::Delete($prevPath)
                [IO.File]::Move($tmpPath, $prevPath)
            } catch {
                $why = Get-HsReason $_
                try { [IO.File]::Move($tmpPath, $logPath) } catch { $kept = [IO.Path]::GetFileName($tmpPath) }
            }
        } catch { $why = Get-HsReason $_ }
    }
    if ($null -eq $why) {
        try {
            $fs = [IO.FileStream]::new($logPath, [IO.FileMode]::Create, [IO.FileAccess]::Write, [IO.FileShare]::Read)
            $w = [IO.StreamWriter]::new($fs, $hsUtf8)
            $w.AutoFlush = $true
            $st.log = $w
        } catch { $why = Get-HsReason $_ }
    }
    if ($null -ne $why) {
        $text = '(host.log cannot be written here.'
        if ($kept) { $text = $text + ' The last run''s log is now in ' + $kept + ', next to this launcher.' }
        Write-HsWindow ($text + ' The host keeps running; its lines show in this window only. Reason: ' + $why + ')')
    }

    $mask = [regex]'\bhs1\.\S+'
    $reader = [IO.StreamReader]::new($in, $hsUtf8)
    try {
        while ($true) {
            $line = $reader.ReadLine()
            if ($null -eq $line) { break }
            if ($st.log) {
                try {
                    $st.log.WriteLine($mask.Replace($line, 'hs1.<hidden: see pairing.txt>'))
                } catch {
                    $st.log = $null
                    Write-HsWindow ('(host.log cannot be written any more. The host keeps running; its lines show in this window only. Reason: ' + (Get-HsReason $_) + ')')
                }
            }
            Write-HsWindow $line
        }
    } catch {}
    try { if ($st.log) { $st.log.Dispose() } } catch {}
    try { if ($st.out) { $st.out.Dispose() } } catch {}
    [Environment]::Exit(0)
}

if ($mode -eq 'show') {
    try { [Console]::Title = $env:HS_TITLE } catch {}
    $was = $null
    try {
        $was = [Console]::OutputEncoding
        [Console]::OutputEncoding = $hsUtf8
    } catch {}
    try { [Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput(), 4096) } catch {}
    try { if ($was) { [Console]::OutputEncoding = $was } } catch {}
    [Environment]::Exit(0)
}

[Environment]::Exit(2)
