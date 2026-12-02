# End-to-end test of packaging/windows/Start hyperspace host.cmd, laid out as in
# the Windows zip (the launcher next to hyperspace-host.exe). CI runs it on the
# Windows runner, which is elevated, so the UAC prompt itself is never shown:
# the elevated relaunch is tested from the command line the launcher builds.
#
#   pwsh scripts/test-launcher.ps1 -Bin target/release -Stream testdata/testsrc_720p.h264
#
# Ports 45821 and 45822. Pairing strings stay out of the output: a failure prints
# the logs with them masked. The launcher folders have a space, parentheses, an
# ampersand, an exclamation mark and a caret in their names (one also a percent
# sign), so that each run also tests the launcher's quoting. Every run starts from an
# empty folder, launcher-test, under -Work (by default the current folder). The test
# stops before it touches anything when -Work is empty, a drive root or a path outside
# the file system (such as HKLM:\), or when launcher-test there is a junction or a
# symbolic link. PowerShell 7.3 or later: older versions drop an empty argument, which
# run 7 passes.
#Requires -Version 7.3
param(
    [string]$Bin = 'target/release',
    [string]$Stream = 'testdata/testsrc_720p.h264',
    # The folder that holds the test's own folder, launcher-test.
    [string]$Work = (Get-Location -PSProvider FileSystem).ProviderPath
)
$ErrorActionPreference = 'Stop'

function Stop-Setup([string]$why) {
    Write-Host "launcher test not started: $why"
    exit 2
}

# The test works only in launcher-test under -Work, and removes that folder before it
# starts. The name is written here, not taken from the command line, so nothing else
# under -Work is touched. A relative -Work is taken from the current folder on disk.
if ([string]::IsNullOrWhiteSpace($Work)) { Stop-Setup '-Work is empty: name the folder that is to hold launcher-test.' }
$full = $null
try { $full = [IO.Path]::GetFullPath($Work, (Get-Location -PSProvider FileSystem).ProviderPath) } catch {}
# A colon after the drive letter marks a path outside the file system: a PowerShell
# location such as HKLM:\ or Env:, or a provider path. A folder that does not exist yet
# is fine: the test creates it.
if ($null -eq $full -or $full.IndexOf(':', 2) -ge 0) { Stop-Setup "-Work '$Work' is a path outside the file system (such as HKLM:\)." }
if ($full.TrimEnd('\', '/') -eq ([string][IO.Path]::GetPathRoot($full)).TrimEnd('\', '/')) {
    Stop-Setup '-Work is a drive root: name a folder for launcher-test.'
}
$Work = [IO.Path]::Combine($full, 'launcher-test')
# A junction or a symbolic link is refused: removing launcher-test must never reach
# into another folder. LinkType names only those two for a folder; the ReparsePoint
# attribute alone would also refuse a cloud-synced folder, which is no link.
# Only a launcher-test (or a drive) that is not there yet passes unchecked; any other
# error, such as access denied, stops the test, since it could hide a link.
$item = $null
try {
    $item = Get-Item -LiteralPath $Work -Force -ErrorAction Stop
} catch [System.Management.Automation.ItemNotFoundException], [System.Management.Automation.DriveNotFoundException] {
} catch {
    Stop-Setup ('launcher-test under -Work cannot be checked for a link (' + $_.Exception.GetType().FullName + ').')
}
if ($null -ne $item -and @('Junction', 'SymbolicLink') -contains [string]$item.LinkType) {
    Stop-Setup 'launcher-test under -Work is a link to another folder (a junction or a symbolic link). Remove the link, then start the test again.'
}

$launcherSrc = Join-Path (Split-Path -Parent $PSScriptRoot) 'packaging\windows\Start hyperspace host.cmd'
$hostExe = (Resolve-Path -LiteralPath (Join-Path $Bin 'hyperspace-host.exe')).Path
$clientExe = (Resolve-Path -LiteralPath (Join-Path $Bin 'hyperspace-client.exe')).Path
$streamPath = (Resolve-Path -LiteralPath $Stream).Path
$winPs = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$cmdExe = Join-Path $env:SystemRoot 'System32\cmd.exe'
$conhost = Join-Path $env:SystemRoot 'System32\conhost.exe'
$mask = 'hs1.<hidden: see pairing.txt>'
# The launcher runs its PowerShell part with this command; keep the two the same.
$psRun = '$t=[IO.File]::ReadAllText($env:HS_SELF); & ([ScriptBlock]::Create($t.Substring($t.LastIndexOf(''#''+''HS-PS'', [StringComparison]::Ordinal))))'

$script:failures = 0
$script:started = [Collections.Generic.List[Diagnostics.Process]]::new()
$script:shown = [Collections.Generic.List[string]]::new()

function Check([string]$what, [bool]$ok) {
    if ($ok) { Write-Host "ok   $what" } else { Write-Host "FAIL $what"; $script:failures++ }
}

function Wait-For([scriptblock]$cond, [double]$seconds) {
    $deadline = [DateTime]::UtcNow.AddSeconds($seconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (& $cond) { return $true }
        Start-Sleep -Milliseconds 200
    }
    return [bool](& $cond)
}

# Reads a file that another process may still be writing (or renaming).
function Read-Shared([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return '' }
    try {
        $share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
        $fs = [IO.FileStream]::new($path, [IO.FileMode]::Open, [IO.FileAccess]::Read, $share)
        try { return [IO.StreamReader]::new($fs, [Text.UTF8Encoding]::new($false)).ReadToEnd() }
        finally { $fs.Dispose() }
    } catch { return '' }
}

function Hide([string]$text) { [regex]::Replace($text, '\bhs1\.\S+', 'hs1.<masked by the test>') }

# A folder as the zip leaves it: the launcher, and the host unless told otherwise.
function New-RunFolder([string]$name, [bool]$withHost = $true) {
    $d = Join-Path $Work $name
    $null = New-Item -ItemType Directory -Force -Path $d
    Copy-Item -LiteralPath $launcherSrc -Destination $d
    if ($withHost) { Copy-Item -LiteralPath $hostExe -Destination $d }
    $script:shown.Add((Join-Path $d 'host.log'))
    $script:shown.Add((Join-Path $d 'host-previous.log'))
    return $d
}

# The launcher in this console, stdin from NUL (its closing pause returns at
# once), everything it writes to the window going to $windowFile.
# $before: cmd.exe commands run first in the same cmd.exe, ending with an ampersand.
# $from: start cmd.exe in that folder and name the launcher relative to it.
function Start-Launcher([string]$dir, [string]$arguments, [string]$windowFile, [string]$before = '', [string]$from = '') {
    $launcher = Join-Path $dir 'Start hyperspace host.cmd'
    if ($from) { $launcher = [IO.Path]::GetRelativePath($from, $launcher) }
    $line = '/d /s /c "' + $before + '"' + $launcher + '" ' + $arguments + ' < NUL > "' + $windowFile + '" 2>&1"'
    if ($from) {
        $p = Start-Process -FilePath $cmdExe -ArgumentList $line -WorkingDirectory $from -NoNewWindow -PassThru
    } else {
        $p = Start-Process -FilePath $cmdExe -ArgumentList $line -NoNewWindow -PassThru
    }
    $null = $p.Handle
    $script:started.Add($p)
    $script:shown.Add($windowFile)
    return $p
}

function Start-Client([string]$arguments, [string]$name) {
    $out = Join-Path $Work "$name.out.txt"
    $err = Join-Path $Work "$name.err.txt"
    $p = Start-Process -FilePath $clientExe -ArgumentList $arguments -RedirectStandardOutput $out -RedirectStandardError $err -NoNewWindow -PassThru
    $null = $p.Handle
    $script:started.Add($p)
    $script:shown.Add($out)
    $script:shown.Add($err)
    return $p
}

function Get-Key([string]$cfg) {
    $text = Read-Shared (Join-Path $cfg 'pairing.txt')
    $fields = $text.Trim().Split('.')
    if ($fields.Count -lt 3 -or $fields[1].Length -lt 16) { return $null }
    return $fields[1]
}

function Pair([string]$cfg, [string]$clientCfg) {
    $ErrorActionPreference = 'Continue'
    $pairing = (Read-Shared (Join-Path $cfg 'pairing.txt')).Trim()
    $null = & $clientExe pair $pairing --config-dir $clientCfg 2>&1
    return $LASTEXITCODE -eq 0
}

# The command line the launcher gives cmd.exe when it asks for elevation.
function Get-ElevateArgs([string]$self, [string]$cfg, [string]$argText) {
    $ErrorActionPreference = 'Continue'
    $env:HS_SELF = $self
    $env:HS_CFG = $cfg
    $env:HS_ARGS = $argText
    try {
        $out = & $winPs -NoLogo -NoProfile -NonInteractive -InputFormat None -Command $psRun elevate-args
        return ($out -join "`n").TrimEnd()
    } finally {
        Remove-Item Env:HS_SELF, Env:HS_CFG, Env:HS_ARGS -ErrorAction SilentlyContinue
    }
}

# A process and all its descendants, as a table of process id to start time. A child
# counts only when it started no earlier than its parent: a process whose own parent
# has exited, and whose parent's id Windows has since given to one of these processes,
# stays out, so the finally never kills it. A process whose start time cannot be read
# stays out too, and so does the whole tree when the root's cannot.
function Get-TreeTimes([int]$rootId) {
    $all = @(Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, CreationDate)
    $born = @{}
    foreach ($p in $all) { if ($null -ne $p.CreationDate) { $born[[int]$p.ProcessId] = [datetime]$p.CreationDate } }
    $tree = @{}
    if (-not $born.ContainsKey($rootId)) { return $tree }
    $tree[$rootId] = $born[$rootId]
    do {
        $added = $false
        foreach ($p in $all) {
            $id = [int]$p.ProcessId
            $parent = [int]$p.ParentProcessId
            if ($id -ne $parent -and $tree.ContainsKey($parent) -and -not $tree.ContainsKey($id) -and
                $born.ContainsKey($id) -and $born[$id] -ge $born[$parent]) {
                $tree[$id] = $born[$id]
                $added = $true
            }
        }
    } while ($added)
    return $tree
}

# The processes of that tree, each with its handle open. A process is kept only when its
# start time, read through that handle, matches the one in the snapshot: a member that
# exits between the snapshot and this lookup may hand its id to another process, which
# then stays out. The snapshot's times are coarser than the process's own, hence the
# 1 ms margin. A process that is gone, or cannot be opened, stays out.
function Get-TreeProcesses([int]$rootId) {
    $tree = Get-TreeTimes $rootId
    foreach ($id in @($tree.Keys)) {
        $p = Get-Process -Id $id -ErrorAction SilentlyContinue
        if ($null -eq $p) { continue }
        try {
            # The handle first: once it is open, the id cannot pass to another process.
            $null = $p.Handle
            $gap = ($p.StartTime.ToUniversalTime() - $tree[$id].ToUniversalTime()).TotalMilliseconds
            if ([Math]::Abs($gap) -le 1) { $p }
        } catch {}
    }
}

# Launcher processes still alive: its Windows PowerShell parts, hosts under $dir.
function Get-Leftovers([string]$dir) {
    @(Get-CimInstance Win32_Process | Where-Object {
        ($_.Name -eq 'powershell.exe' -and [string]$_.CommandLine -like '*HS-PS*') -or
        ($_.ExecutablePath -and $_.ExecutablePath.StartsWith($dir, [StringComparison]::OrdinalIgnoreCase))
    })
}

try {
    if (Test-Path -LiteralPath $Work) { Remove-Item -LiteralPath $Work -Recurse -Force }
    $null = New-Item -ItemType Directory -Force -Path $Work

    # --- 1. A session through the launcher, then a second start in the same folder.
    Write-Host '--- run 1: a session through the launcher (an elevated account: no UAC step)'
    $run1 = New-RunFolder 'run 1 (1) a&b!c^d'
    # A fltmc.bat and a timeout.bat in the launcher's folder must not run: cmd.exe looks
    # in the current folder before PATH, and a batch file called without CALL never
    # returns. fltmc is reached on this run; timeout only after a real elevation, which
    # this runner never does, so its stray copy proves nothing here.
    $stray = Join-Path $Work 'stray-ran.txt'
    foreach ($n in 'fltmc.bat', 'timeout.bat') {
        [IO.File]::WriteAllText((Join-Path $run1 $n), '@>"' + $stray + '" echo ' + $n + "`r`n" + '@exit /b 0' + "`r`n", [Text.Encoding]::ASCII)
    }
    $cfg1 = Join-Path $Work ('cfg-' + [char]0xE9)
    $win1 = Join-Path $Work 'run1-window.txt'
    $l1 = Start-Launcher $run1 ('--once --port 45821 --file "' + $streamPath + '" --no-upnp --no-dht --config-dir "' + $cfg1 + '"') $win1
    $ready = Wait-For { Test-Path -LiteralPath (Join-Path $cfg1 'pairing.txt') } 60
    Check 'run 1: the host started and wrote pairing.txt' $ready
    $key1 = $null
    if ($ready) {
        Start-Sleep -Milliseconds 500
        $key1 = Get-Key $cfg1
        Check 'run 1: the client pairs' (Pair $cfg1 (Join-Path $Work 'client1'))
        $c1 = Start-Client ('127.0.0.1:45821 --config-dir "' + (Join-Path $Work 'client1') + '" --headless --frames 30') 'client1'
        Check 'run 1: the client gets 30 frames and exits 0' ($c1.WaitForExit(60000) -and $c1.ExitCode -eq 0)
    }
    Check 'run 1: the launcher ends after the host, its pause reading NUL' ($l1.WaitForExit(60000))
    Check 'run 1: the launcher ends with exit code 0' ($l1.HasExited -and $l1.ExitCode -eq 0)
    Check 'run 1: no fltmc.bat in the launcher folder ran' (-not (Test-Path -LiteralPath $stray))
    $log1 = Read-Shared (Join-Path $run1 'host.log')
    $w1 = Read-Shared $win1
    Check 'host.log has the startup line' ($log1 -match 'hyperspace-host \S+ listening on udp')
    Check 'host.log has the session' ($log1 -match 'client \S+ connected')
    Check 'host.log keeps non-ASCII text (UTF-8)' ($log1.Contains($cfg1))
    # The RemoteException checks are regression guards: cmd.exe merges the host's
    # stderr into stdout before Windows PowerShell reads it, so they cannot fail
    # today. They catch a change that lets PowerShell read the host's stderr itself.
    Check 'host.log has no RemoteException line' (-not $log1.Contains('RemoteException'))
    Check 'host.log does not hold the pairing key' ($null -ne $key1 -and -not $log1.Contains($key1))
    Check 'host.log has the masked pairing string' ($log1.Contains($mask))
    Check 'the window shows the pairing string unmasked' ($null -ne $key1 -and $w1.Contains($key1))
    Check 'the window has no RemoteException line' (-not $w1.Contains('RemoteException'))
    Check 'the window says the host stopped' ($w1.Contains('The host has stopped. Press a key to close this window.'))

    $win1b = Join-Path $Work 'run1b-window.txt'
    $l1b = Start-Launcher $run1 '--version' $win1b
    Check 'run 1, second start: the launcher ends with exit code 0' ($l1b.WaitForExit(30000) -and $l1b.ExitCode -eq 0)
    $prev = Read-Shared (Join-Path $run1 'host-previous.log')
    $log1b = Read-Shared (Join-Path $run1 'host.log')
    Check 'run 1, second start: host-previous.log is the first run''s host.log, unchanged' ($log1.Length -gt 0 -and $prev -eq $log1)
    Check 'host.log has the second run only' ($log1b -match 'hyperspace-host \d' -and $log1b -notmatch 'listening on udp')
    Check 'host.log of the second run has no RemoteException line' (-not $log1b.Contains('RemoteException'))

    $win1c = Join-Path $Work 'run1c-window.txt'
    $l1c = Start-Launcher $run1 '--no-such-option' $win1c
    $ended1c = $l1c.WaitForExit(30000)
    # With host.log the launcher ends with 0 whatever the host's exit code: passing it
    # on would take a second batch in the pipe, and with it a second Ctrl+C question.
    # Run 5 checks the host's exit code on the path without host.log.
    Check 'run 1, third start: the launcher ends with exit code 0, as it does with host.log' ($ended1c -and $l1c.ExitCode -eq 0)
    Check 'run 1, third start: the window and host.log have the host error' ((Read-Shared $win1c).Contains("unknown option '--no-such-option'") -and (Read-Shared (Join-Path $run1 'host.log')).Contains("unknown option '--no-such-option'"))
    # This rotation replaces the host-previous.log that the second start made.
    $prev1c = Read-Shared (Join-Path $run1 'host-previous.log')
    Check 'run 1, third start: host-previous.log is the second run''s host.log' ($log1b.Length -gt 0 -and $prev1c -eq $log1b)
    Check 'run 1: no temporary file is left from the rotations' (@(Get-ChildItem -LiteralPath $run1 -Filter 'host-rotating-*').Count -eq 0)

    # --- 2. No host next to the launcher.
    Write-Host '--- run 2: the launcher alone in its folder'
    $run2 = New-RunFolder 'run 2 (2) a&b!c^d' $false
    $win2 = Join-Path $Work 'run2-window.txt'
    $l2 = Start-Launcher $run2 '' $win2
    $ended2 = $l2.WaitForExit(30000)
    Check 'run 2: the launcher says the host is missing and exits 1' ($ended2 -and $l2.ExitCode -eq 1 -and (Read-Shared $win2).Contains('hyperspace-host.exe is not in this folder'))

    # --- 3. The elevated relaunch: the command line the launcher builds for it.
    Write-Host '--- run 3: the elevated relaunch, in its own console window, closed during a session'
    $run3 = New-RunFolder 'run 3 (3) a&b!c^d'
    $self3 = Join-Path $run3 'Start hyperspace host.cmd'
    $cfgKept = Join-Path $Work 'cfg kept (3) a&b!c^d'
    $cfgOther = Join-Path $Work 'cfg-other'
    $q = [string][char]34
    $hostArgs = '--port 45822 --file ' + $q + $streamPath + $q + ' --no-upnp --no-dht'
    $a3 = Get-ElevateArgs $self3 $cfgKept $hostArgs
    $want3 = '/d /s /c ' + $q + $q + $self3 + $q + ' /hs-elevated --config-dir ' + $q + $cfgKept + $q + ' ' + $hostArgs + $q
    Check 'elevation passes the settings folder of the account that started it' ($a3 -eq $want3)
    $aOwn = Get-ElevateArgs $self3 $cfgKept ('--config-dir ' + $q + $cfgOther + $q + ' --version')
    $wantOwn = '/d /s /c ' + $q + $q + $self3 + $q + ' /hs-elevated --config-dir ' + $q + $cfgOther + $q + ' --version' + $q
    Check 'elevation keeps a --config-dir given by the caller, and only that one' ($aOwn -eq $wantOwn)
    $aNone = Get-ElevateArgs $self3 $cfgKept ''
    $wantNone = '/d /s /c ' + $q + $q + $self3 + $q + ' /hs-elevated --config-dir ' + $q + $cfgKept + $q + $q
    Check 'elevation with no arguments (a double-click)' ($aNone -eq $wantNone)

    # Run cmd.exe with that command line in a classic console window of its own, as
    # Windows does after Yes. conhost.exe parses its own command line again, so it
    # runs a Windows PowerShell (its code encoded, which that parse leaves alone) that
    # starts cmd.exe in that console with the one string as it is (-ArgumentList):
    # no batch parse, which would leave the launcher's path outside quotes.
    $wrapper = '$p = Start-Process -FilePath ''' + $cmdExe + ''' -ArgumentList ''' + $a3.Replace("'", "''") + ''' -NoNewWindow -PassThru; $p.WaitForExit()'
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($wrapper))
    $con = Start-Process -FilePath $conhost -ArgumentList ($winPs + ' -NoLogo -NoProfile -NonInteractive -EncodedCommand ' + $encoded) -PassThru
    $script:started.Add($con)
    $ready3 = Wait-For { Test-Path -LiteralPath (Join-Path $cfgKept 'pairing.txt') } 60
    Check 'run 3: the elevated host uses the settings folder passed to it' $ready3
    $log3path = Join-Path $run3 'host.log'
    if ($ready3) {
        Start-Sleep -Milliseconds 500
        $key3 = Get-Key $cfgKept
        Check 'run 3: the client pairs' (Pair $cfgKept (Join-Path $Work 'client3'))
        $c3 = Start-Client ('127.0.0.1:45822 --config-dir "' + (Join-Path $Work 'client3') + '" --headless') 'client3'
        Check 'run 3: the session starts' (Wait-For { (Read-Shared $log3path) -match 'client \S+ connected' } 30)
        Start-Sleep -Seconds 2
        $script:window = $null
        $found = Wait-For {
            # Only this console's processes: the step's own console must stay open.
            $script:window = Get-TreeProcesses $con.Id |
                Where-Object { $_.MainWindowTitle -like '*hyperspace host - close this window to stop it*' } |
                Select-Object -First 1
            $null -ne $script:window
        } 15
        if ($found) {
            Write-Host "     window title: $($script:window.MainWindowTitle) (process: $($script:window.ProcessName))"
        } else {
            Get-TreeProcesses $con.Id | ForEach-Object {
                Write-Host "     started process: $($_.ProcessName) $($_.Id), window title: '$($_.MainWindowTitle)'"
            }
            Get-Process | Where-Object { $_.MainWindowTitle -like '*hyperspace host*' } | ForEach-Object {
                Write-Host "     a window with that title outside the started processes: $($_.ProcessName), $($_.MainWindowTitle)"
            }
        }
        Check 'run 3: the window has the title' $found
        if ($found) {
            # Every process of that console, the encoded wrapper among them: it holds no
            # "HS-PS" text, so Get-Leftovers alone would not see it left behind.
            $tree3 = [Collections.Generic.List[Diagnostics.Process]]::new()
            foreach ($p in @(Get-TreeProcesses $con.Id)) { $tree3.Add($p); $script:started.Add($p) }
            Write-Host "     processes of that console: $(($tree3 | ForEach-Object { $_.ProcessName }) -join ', ')"
            $null = $script:window.CloseMainWindow()
            $cEnded = $c3.WaitForExit(20000)
            $cText = (Read-Shared (Join-Path $Work 'client3.out.txt')) + (Read-Shared (Join-Path $Work 'client3.err.txt'))
            Check 'run 3: closing the window ends the client cleanly (exit 0)' ($cEnded -and $c3.ExitCode -eq 0)
            Check 'run 3: the client got the host goodbye' ($cText.Contains('host closed the session: peer quit') -and $cText.Contains('CLIENT OK'))
            Check 'run 3: host.log has the shutdown and the session end' (Wait-For {
                $t = Read-Shared $log3path
                $t.Contains('shutting down') -and $t -match 'session \d+ ended after'
            } 15)
            $t3 = Read-Shared $log3path
            Check 'run 3: host.log does not hold the pairing key' ($null -ne $key3 -and -not $t3.Contains($key3) -and $t3.Contains($mask))
            # A regression guard, as in run 1: it cannot fail today.
            Check 'run 3: host.log has no RemoteException line' (-not $t3.Contains('RemoteException'))
            $gone3 = Wait-For { (Get-Leftovers $Work).Count -eq 0 -and @($tree3 | Where-Object { -not $_.HasExited }).Count -eq 0 } 15
            if (-not $gone3) {
                foreach ($p in $tree3) { if (-not $p.HasExited) { Write-Host "     still running: $($p.ProcessName) $($p.Id)" } }
                foreach ($x in (Get-Leftovers $Work)) { Write-Host "     still running: $($x.Name) $($x.ProcessId)" }
            }
            Check 'run 3: no process of that window is left (wrapper, launcher, host)' $gone3
        }
    }

    # --- 4. host.log held open by another program, then as a running launcher holds
    # it (write, others may read), then host-previous.log held: one message, the host
    # still runs, and both logs stay as they were. Both hold an earlier run, which a
    # rotation that deleted host-previous.log before it moved host.log would lose.
    Write-Host '--- run 4: host.log cannot be written'
    $run4 = New-RunFolder 'run 4 (4) a&b!c^d 100%'
    $log4path = Join-Path $run4 'host.log'
    $prev4path = Join-Path $run4 'host-previous.log'
    $seedLog4 = "the last run, kept by the test`r`n"
    $seed4 = "an earlier run, kept by the test`r`n"
    [IO.File]::WriteAllText($log4path, $seedLog4, [Text.Encoding]::ASCII)
    [IO.File]::WriteAllText($prev4path, $seed4, [Text.Encoding]::ASCII)
    $holds = @(
        @{ name = 'host.log held by another program'; path = $log4path; share = [IO.FileShare]::None },
        @{ name = 'host.log held by another launcher'; path = $log4path; share = [IO.FileShare]::Read },
        @{ name = 'host-previous.log held by another program'; path = $prev4path; share = [IO.FileShare]::Read }
    )
    foreach ($hold in $holds) {
        $win4 = Join-Path $Work ('run4-' + $hold.name.Replace(' ', '-') + '-window.txt')
        $held = [IO.File]::Open($hold.path, [IO.FileMode]::Open, [IO.FileAccess]::Write, $hold.share)
        try {
            $l4 = Start-Launcher $run4 '--version' $win4
            $ended4 = $l4.WaitForExit(30000)
        } finally { $held.Dispose() }
        $w4 = Read-Shared $win4
        $said = $w4.IndexOf('(host.log cannot be written here.')
        $shownVersion = [regex]::Match($w4, 'hyperspace-host \d')
        $label = "run 4, $($hold.name)"
        # The whole line goes to the CI log. Its English sentences come first, then the
        # error's code and its text, which is in the language of Windows and may hold the
        # folder's path, parentheses included. The match is case-sensitive.
        $line4 = [regex]::Match($w4, '(?m)^\(host\.log cannot be written[^\r\n]*').Value
        Write-Host "     window line: $line4"
        $shape4 = [regex]::Match($line4, '^\(host\.log cannot be written here\. The host keeps running; its lines show in this window only\. Reason: 0x[0-9A-F]{8} \S.*\)$')
        Check "${label}: the launcher ends" ($ended4 -and $l4.ExitCode -eq 0)
        Check "${label}: the window says once that host.log cannot be written" ([regex]::Matches($w4, 'host\.log cannot be written').Count -eq 1)
        Check "${label}: that line has its English sentences first, then 0x and 8 hex digits, then the error's text" ($shape4.Success)
        Check "${label}: the host still runs, its lines shown after that message" ($said -ge 0 -and $shownVersion.Success -and $shownVersion.Index -gt $said -and $w4.Contains('The host has stopped'))
        Check "${label}: host.log is left as it was" ((Read-Shared $log4path) -eq $seedLog4)
        Check "${label}: host-previous.log keeps the earlier run" ((Read-Shared $prev4path) -eq $seed4)
        Check "${label}: no temporary file is left" (@(Get-ChildItem -LiteralPath $run4 -Filter 'host-rotating-*').Count -eq 0)
    }

    # Then a first run in a folder where no file can be created: an explicit Deny entry
    # for this account on creating files and folders there. Such an entry binds an
    # elevated administrator too, as long as nothing uses backup semantics (nothing
    # here does). The test first tries to create a file there itself: should this
    # runner not be refused, that check fails, so the case never passes on a folder
    # that could be written. The entry is removed in a finally, before anything else
    # runs, so that the folder guards and the removal of launcher-test work as before.
    $run4d = New-RunFolder 'run 4 no write (4) a&b!c^d 100%'
    $win4d = Join-Path $Work 'run4-folder-that-cannot-be-written-window.txt'
    $label = 'run 4, a folder that cannot be written'
    $icacls = Join-Path $env:SystemRoot 'System32\icacls.exe'
    $sid4d = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $ended4 = $false
    $l4 = $null
    $undone4d = $false
    try {
        $out4d = & $icacls $run4d /deny ('*' + $sid4d + ':(WD,AD)') 2>&1
        $denied4d = $LASTEXITCODE -eq 0
        if (-not $denied4d) { Write-Host "     icacls /deny: $out4d" }
        Check "${label}: the Deny entry is set" $denied4d
        $probe4d = Join-Path $run4d 'probe.txt'
        $refused4d = $false
        try { [IO.File]::WriteAllText($probe4d, 'x') } catch {
            $e = $_.Exception
            while ($e.InnerException) { $e = $e.InnerException }
            $refused4d = $e -is [UnauthorizedAccessException]
            Write-Host ('     the test''s own file there: 0x{0:X8} {1}' -f $e.HResult, $e.Message)
        }
        Check "${label}: this elevated runner cannot create a file there either" $refused4d
        $l4 = Start-Launcher $run4d '--version' $win4d
        $ended4 = $l4.WaitForExit(30000)
    } finally {
        $out4u = & $icacls $run4d /remove:d ('*' + $sid4d) 2>&1
        $undone4d = $LASTEXITCODE -eq 0
        if (-not $undone4d) { Write-Host "     icacls /remove:d: $out4u" }
    }
    Check "${label}: the Deny entry is removed again" $undone4d
    $w4 = Read-Shared $win4d
    $said = $w4.IndexOf('(host.log cannot be written here.')
    $shownVersion = [regex]::Match($w4, 'hyperspace-host \d')
    $line4 = [regex]::Match($w4, '(?m)^\(host\.log cannot be written[^\r\n]*').Value
    Write-Host "     window line: $line4"
    $shape4 = [regex]::Match($line4, '^\(host\.log cannot be written here\. The host keeps running; its lines show in this window only\. Reason: 0x[0-9A-F]{8} \S.*\)$')
    Check "${label}: the launcher ends" ($ended4 -and $l4.ExitCode -eq 0)
    Check "${label}: the window says once that host.log cannot be written" ([regex]::Matches($w4, 'host\.log cannot be written').Count -eq 1)
    Check "${label}: that line has its English sentences first, then 0x and 8 hex digits, then the error's text" ($shape4.Success)
    Check "${label}: the code on that line is 0x80070005 (access denied)" ($line4.Contains('Reason: 0x80070005 '))
    Check "${label}: the host still runs, its lines shown after that message" ($said -ge 0 -and $shownVersion.Success -and $shownVersion.Index -gt $said -and $w4.Contains('The host has stopped'))
    Check "${label}: no host.log, temporary file or other new file is there" (@(Get-ChildItem -LiteralPath $run4d -Force | Where-Object { $_.Name -notin @('Start hyperspace host.cmd', 'hyperspace-host.exe') }).Count -eq 0)
    # The removal is measured as the setting was: the test creates a file there again
    # and deletes it (only that file, never the folder).
    $probe4u = Join-Path $run4d 'probe after the removal.txt'
    $writable4d = $false
    try {
        [IO.File]::WriteAllText($probe4u, 'x')
        [IO.File]::Delete($probe4u)
        $writable4d = -not (Test-Path -LiteralPath $probe4u)
    } catch {
        $e = $_.Exception
        while ($e.InnerException) { $e = $e.InnerException }
        Write-Host ('     the test''s own file there, after the removal: 0x{0:X8} {1}' -f $e.HResult, $e.Message)
    }
    Check "${label}: after the removal, the test creates a file there and deletes it again" $writable4d

    # --- 5. No Windows PowerShell, then one that does not run: the launcher says
    # which, asks for no administrator rights, and starts the host as it is.
    # SystemRoot is changed for that cmd.exe only, so the launcher looks for
    # powershell.exe under a folder of this test. The fake SystemRoot reaches the host
    # too, and a session there may fail at its first socket: run 5 must keep to
    # --version and --no-such-option, which both stop while the host reads its
    # arguments, before any socket opens.
    Write-Host '--- run 5: Windows PowerShell missing, then not running'
    $run5 = New-RunFolder 'run 5 (5) a&b!c^d'
    $fakeRoot = Join-Path $Work 'fake-root'
    $null = New-Item -ItemType Directory -Force -Path $fakeRoot
    $setRoot = 'set "SystemRoot=' + $fakeRoot + '" & '
    $cases = @(
        @{ name = 'missing'; why = 'Windows PowerShell is not on this PC, so the host starts in this window without host.log.' },
        @{ name = 'not running'; why = 'Windows PowerShell does not run here (it may be blocked), so the host starts in this window without host.log.' }
    )
    foreach ($case in $cases) {
        if ($case.name -eq 'not running') {
            # A powershell.exe that fails at once: a copy of the host, which refuses -NoLogo.
            $fakePs = Join-Path $fakeRoot 'System32\WindowsPowerShell\v1.0'
            $null = New-Item -ItemType Directory -Force -Path $fakePs
            Copy-Item -LiteralPath $hostExe -Destination (Join-Path $fakePs 'powershell.exe')
        }
        $win5 = Join-Path $Work ('run5-' + $case.name.Replace(' ', '-') + '-window.txt')
        $l5 = Start-Launcher $run5 '--version' $win5 $setRoot
        $ended5 = $l5.WaitForExit(30000)
        $w5 = Read-Shared $win5
        Check "run 5, PowerShell $($case.name): the launcher ends" ($ended5 -and $l5.ExitCode -eq 0)
        Check "run 5, PowerShell $($case.name): the window names the cause" ($w5.Contains($case.why))
        # This check tests the order of the launcher's steps. fltmc.exe is called by its
        # full path, so it is missing under the fake SystemRoot: a launcher that asked
        # fltmc before it checked Windows PowerShell would print the elevation line.
        Check "run 5, PowerShell $($case.name): no administrator rights are asked for" (-not $w5.Contains('Asking Windows for administrator rights') -and -not $w5.Contains('Windows gave no administrator rights') -and -not $w5.Contains('new administrator window'))
        # fltmc.exe and timeout.exe are missing here too. This path does not call them;
        # were it to, cmd.exe's error for a missing program must stay out of the window.
        Check "run 5, PowerShell $($case.name): cmd.exe prints no missing-program error" (-not $w5.Contains('is not recognized') -and -not $w5.Contains('cannot find the path'))
        Check "run 5, PowerShell $($case.name): the host runs in the window" ($w5 -match 'hyperspace-host \d' -and $w5.Contains('The host has stopped'))
        # A regression guard: without a Windows PowerShell that runs, nothing here can
        # write host.log, so it cannot fail today.
        Check "run 5, PowerShell $($case.name): no host.log" (-not (Test-Path -LiteralPath (Join-Path $run5 'host.log')))
    }
    # Still with the PowerShell that does not run. A fake SystemRoot is safe here: the
    # host stops while it reads its arguments, before it opens anything.
    $win5e = Join-Path $Work 'run5-exit-code-window.txt'
    $l5e = Start-Launcher $run5 '--no-such-option' $win5e $setRoot
    $ended5e = $l5e.WaitForExit(30000)
    Check 'run 5, without host.log: the launcher exits with the host exit code (2)' ($ended5e -and $l5e.ExitCode -eq 2 -and (Read-Shared $win5e).Contains("unknown option '--no-such-option'"))

    # --- 6. The launcher named by a relative path, from the folder that holds it:
    # it must find itself and the host after it changes to its own folder.
    Write-Host '--- run 6: the launcher by a relative path'
    $run6 = New-RunFolder 'run 6 (6) a&b!c^d'
    $win6 = Join-Path $Work 'run6-window.txt'
    $l6 = Start-Launcher $run6 '--version' $win6 '' $Work
    $ended6 = $l6.WaitForExit(30000)
    $w6 = Read-Shared $win6
    Check 'run 6: the launcher ends with exit code 0' ($ended6 -and $l6.ExitCode -eq 0)
    Check 'run 6: the host runs in the window' ($w6 -match 'hyperspace-host \d' -and $w6.Contains('The host has stopped'))
    Check 'run 6: host.log is written next to the launcher' ((Read-Shared (Join-Path $run6 'host.log')) -match 'hyperspace-host \d')

    # --- 7. The test's own guards: an empty -Work, a drive root, a -Work outside the
    # file system, and a launcher-test that is a junction to another folder are refused
    # before anything is removed. Each case runs this test again in a child, with a -Bin
    # that does not exist: should a guard fail, the child stops there with exit 1,
    # before it removes anything or starts a host. Exit 2 thus shows that the guard
    # came first; the junction's target keeping its file is only a sanity check.
    Write-Host '--- run 7: the test refuses an unsafe -Work'
    $noBin7 = Join-Path $Work 'no bin (7)'
    function Get-Refusal7([string]$w) {
        $out = (& (Join-Path $PSHOME 'pwsh.exe') -NoLogo -NoProfile -NonInteractive -File $PSCommandPath -Bin $noBin7 -Work $w) -join "`n"
        [pscustomobject]@{ Rc = $LASTEXITCODE; Out = $out }
    }
    $r7 = Get-Refusal7 ''
    Check 'run 7: the test refuses an empty -Work' ($r7.Rc -eq 2 -and $r7.Out.Contains('launcher test not started: -Work is empty'))
    $r7 = Get-Refusal7 ($env:SystemDrive + '\')
    Check 'run 7: the test refuses a drive root as -Work' ($r7.Rc -eq 2 -and $r7.Out.Contains('launcher test not started: -Work is a drive root'))
    $r7 = Get-Refusal7 'HKLM:\'
    Check 'run 7: the test refuses a -Work outside the file system (HKLM:\)' ($r7.Rc -eq 2 -and $r7.Out.Contains('is a path outside the file system'))
    $parent7 = Join-Path $Work 'guard (7)'
    $target7 = Join-Path $Work 'guard target (7)'
    $null = New-Item -ItemType Directory -Force -Path $parent7, $target7
    $kept7 = Join-Path $target7 'kept.txt'
    [IO.File]::WriteAllText($kept7, "kept`r`n", [Text.Encoding]::ASCII)
    $link7 = Join-Path $parent7 'launcher-test'
    $null = New-Item -ItemType Junction -Path $link7 -Target $target7
    $r7 = Get-Refusal7 $parent7
    Check 'run 7: the test refuses a launcher-test that is a junction, before any removal' ($r7.Rc -eq 2 -and $r7.Out.Contains('launcher test not started: launcher-test under -Work is a link') -and (Test-Path -LiteralPath $kept7))
    [IO.Directory]::Delete($link7)
    Check 'at the end: no host or launcher process is left' (Wait-For { (Get-Leftovers $Work).Count -eq 0 } 15)
} catch {
    Write-Host "FAIL the test itself: $($_.Exception.Message)"
    $script:failures++
} finally {
    foreach ($p in $script:started) { try { if (-not $p.HasExited) { $p.Kill($true) } } catch {} }
    foreach ($x in (Get-Leftovers $Work)) { try { Stop-Process -Id $x.ProcessId -Force } catch {} }
}

if ($script:failures -gt 0) {
    foreach ($f in $script:shown) {
        if (Test-Path -LiteralPath $f) {
            Write-Host "--- $f"
            Write-Host (Hide (Read-Shared $f))
        }
    }
    Write-Host "$($script:failures) launcher check(s) failed"
    exit 1
}
Write-Host 'launcher: all checks passed'
exit 0
