# irm https://github.com/junderdo/loopherd/releases/latest/download/install.ps1 | iex
#
# Installs a released loopherd on Windows: unpacks the release into
# %LOCALAPPDATA%\Programs\loopherd\<tag>, points the bin junction beside it
# at that folder, puts bin on the user Path, then, like install.sh, installs
# the Claude hooks and skill, offers the extras through Git Bash, runs
# `loopherd setup`, prints a summary of what it chose, runs `loopherd doctor`
# and, last, names the next step. Each release has its own folder, so a
# running loopherd.exe is never overwritten.
# LOOPHERD_NO_SPLASH=1 skips the splash. LOOPHERD_UPDATE=1, set by `loopherd
# update`, asks none of the offers. LOOPHERD_VERSION=vX.Y.Z pins a release;
# LOOPHERD_RELEASE_BASE replaces https://github.com/junderdo/loopherd/releases;
# LOOPHERD_PATH_KEY, for tests, names the HKCU key whose Path it edits in
# place of Environment.
# Unless it does, the installed tag is recorded in <config dir>\install.toml
# for `loopherd update`. It takes no arguments.
# LOOPHERD_SETUP_RC=<file>, for scripts/install-test, is where setup's exit
# code goes, since a failed setup still leaves this script succeeding.

# Run as a file, its own arguments; piped into iex, it has none. Under iex this
# runs in the caller's strict mode, so it reads no property that may be $null.
if ((Test-Path variable:args) -and $args.Count -and $MyInvocation.MyCommand -is [System.Management.Automation.ExternalScriptInfo]) {
    throw "install: takes no arguments (given: $args); set LOOPHERD_VERSION=vX.Y.Z to pin a release"
}

# A script block, so `irm | iex` leaves the caller's session as it was.
& {
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

# A release's copy carries its tag, so it installs that release, not the latest.
$releaseTag = ''

$target = "x86_64-pc-windows-msvc"
$zip = "loopherd-$target.zip"

# Breaks at spaces to fit 80 columns; a longer word, such as a path, stays whole.
function Say([string]$Message) {
    $line = "install:"
    foreach ($word in ($Message -split ' ')) {
        if ($line.Length + 1 + $word.Length -gt 80) {
            Write-Host $line
            $line = "  $word"
        } else {
            $line = "$line $word"
        }
    }
    Write-Host $line
}

# A throw, not exit, which under `iex` would close the caller's PowerShell.
function Fail([string]$Message) { throw "install: $Message" }

function Get-Download([string]$Url, [string]$To) {
    & curl.exe -fsSL -o $To $Url
    if ($LASTEXITCODE -ne 0) { Fail "could not download $Url" }
}

function Test-Checksum([string]$Dir, [string]$File) {
    $expected = Get-Content -LiteralPath (Join-Path $Dir "SHA256SUMS") |
        ForEach-Object {
            $fields = $_ -split '\s+', 2
            if ($fields.Count -eq 2 -and $fields[1].TrimStart('*') -eq $File) { $fields[0] }
        } |
        Select-Object -First 1
    if (-not $expected) { Fail "SHA256SUMS lists no $File" }
    # .NET, not Get-FileHash: under a PowerShell 7 parent's PSModulePath, 5.1 can't load that cmdlet.
    $stream = [IO.File]::OpenRead((Join-Path $Dir $File))
    try {
        $sha = [Security.Cryptography.SHA256]::Create()
        $actual = ([BitConverter]::ToString($sha.ComputeHash($stream)) -replace '-', '').ToLowerInvariant()
    } finally {
        $stream.Dispose()
    }
    if ($actual -ne $expected.ToLowerInvariant()) {
        Fail "checksum mismatch for $File (expected $expected, got $actual); installed nothing"
    }
}

# The tag names a folder under the install root, so nothing else may pass.
function Assert-Tag([string]$Tag, [string]$From) {
    if ($Tag -cnotmatch '^v?[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$') {
        Fail "$From gives '$Tag', not a release tag vX.Y.Z; installed nothing"
    }
}

function New-Aside([string]$Dir, [string]$Kind) {
    return Join-Path (Split-Path -Parent $Dir) ".$Kind.$([Guid]::NewGuid().ToString('N'))"
}

# A running exe can't be opened for writing, though its folder can still be moved.
# A scanner refuses too, so a refusal counts only while a process's image is in $Dir.
# Throws when it can't look for one, which leaves open whether it runs.
function Test-Running([string]$Dir) {
    $exe = Join-Path $Dir "loopherd.exe"
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { return $false }
    try {
        [IO.File]::Open($exe, 'Open', 'ReadWrite', 'None').Dispose()
        return $false
    } catch {
        $e = $_.Exception
        while ($e.InnerException) { $e = $e.InnerException }
        $ERROR_SHARING_VIOLATION = 32
        if (($e.HResult -band 0xffff) -ne $ERROR_SHARING_VIOLATION) { return $false }
    }
    $prefix = (Get-LongPath $Dir).TrimEnd('\') + '\'
    $running = [Diagnostics.Process]::GetProcesses() | Where-Object {
        $image = Get-ImagePath $_.Id
        $image -and (Get-LongPath $image).StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)
    }
    return [bool]$running
}

function Initialize-Native {
    if ("Loopherd.Native" -as [type]) { return }
    Add-Type -Namespace Loopherd -Name Native -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError = true)]
public static extern System.IntPtr OpenProcess(uint access, bool inherit, int pid);
[System.Runtime.InteropServices.DllImport("kernel32.dll")]
public static extern bool CloseHandle(System.IntPtr handle);
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
public static extern bool QueryFullProcessImageName(System.IntPtr process, uint flags, System.Text.StringBuilder name, ref uint size);
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
public static extern uint GetLongPathName(string shortPath, System.Text.StringBuilder longPath, uint size);
'@
}

# The image a process runs, with the bin junction it may have started through resolved
# (Get-Process's Path keeps bin); $null for one this user can't query.
function Get-ImagePath([int]$Id) {
    Initialize-Native
    $PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    $process = [Loopherd.Native]::OpenProcess($PROCESS_QUERY_LIMITED_INFORMATION, $false, $Id)
    if ($process -eq [IntPtr]::Zero) { return $null }
    try {
        $name = New-Object System.Text.StringBuilder 32768
        $size = [uint32]$name.Capacity
        if (-not [Loopherd.Native]::QueryFullProcessImageName($process, 0, $name, [ref]$size)) { return $null }
        return $name.ToString()
    } finally {
        [Loopherd.Native]::CloseHandle($process) | Out-Null
    }
}

# A path spelled in full, so one with 8.3 short names, as %TEMP% may hold, compares equal.
function Get-LongPath([string]$Path) {
    Initialize-Native
    $long = New-Object System.Text.StringBuilder 32768
    if ([Loopherd.Native]::GetLongPathName($Path, $long, [uint32]$long.Capacity) -eq 0) { return $Path }
    return $long.ToString()
}

function Format-Stuck([string]$Dir, $Why) {
    return "could not move $Dir aside, so it stays: $Why; close what holds it open, such as a shell whose working folder is in it, and run this installer again"
}

function Format-Unscanned([string]$Dir, $Why) {
    return "kept $Dir as it is: couldn't tell whether a loopherd.exe in it is running: $Why"
}

function Move-Aside([string]$Dir) {
    $aside = New-Aside $Dir "old"
    Move-Item -LiteralPath $Dir -Destination $aside
    return $aside
}

# Why $Dir could not be moved, or nothing once it is gone, runs or may run.
function Remove-Unused([string]$Dir) {
    # Apart from the move, so a scan that fails isn't taken for a folder that won't move.
    try {
        if (Test-Running $Dir) { return }
    } catch {
        Say (Format-Unscanned $Dir $_)
        return
    }
    try {
        $aside = Move-Aside $Dir
    } catch {
        return Format-Stuck $Dir $_
    }
    Remove-Item -LiteralPath $aside -Recurse -Force -ErrorAction SilentlyContinue
}

# Puts $Fresh in place as $Release, or says why it leaves $Release as it was.
function Set-Release([string]$Fresh, [string]$Release) {
    if (-not (Test-Path -LiteralPath $Release)) {
        Move-Item -LiteralPath $Fresh -Destination $Release
        return
    }
    try {
        $running = Test-Running $Release
    } catch {
        Say (Format-Unscanned $Release $_)
        return
    }
    if ($running) {
        Say "kept $Release as it is: a loopherd.exe in it is running"
        return
    }
    try {
        $aside = Move-Aside $Release
    } catch {
        Fail (Format-Stuck $Release $_)
    }
    try {
        Move-Item -LiteralPath $Fresh -Destination $Release
    } catch {
        Move-Item -LiteralPath $aside -Destination $Release
        Fail "could not put the new release in place at ${Release}, so it keeps the one before: $_"
    }
    Remove-Item -LiteralPath $aside -Recurse -Force -ErrorAction SilentlyContinue
}

# Listed, not Test-Path, which follows a junction and misses one whose target is gone.
function Get-Junction([string]$Link) {
    $item = Get-ChildItem -LiteralPath (Split-Path -Parent $Link) -Force |
        Where-Object { $_.Name -eq (Split-Path -Leaf $Link) }
    if ($item -and $item.LinkType -ne "Junction") { Fail "$Link isn't the junction this installer makes; move it away and run it again" }
    return $item
}

# Points $Link at $To, or, given no $To, takes $Link away.
function Set-Junction([string]$Link, [string]$To) {
    # Not Remove-Item -Recurse, which can follow a junction into its target.
    if (Get-Junction $Link) { [IO.Directory]::Delete($Link, $false) }
    if ($To) { New-Item -ItemType Junction -Path $Link -Target $To | Out-Null }
}

function Add-UserPath([string]$Dir) {
    $name = if ($env:LOOPHERD_PATH_KEY) { $env:LOOPHERD_PATH_KEY } else { "Environment" }
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($name)
    try {
        $current = $key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $entries = @($current -split ';' | Where-Object { $_ })
        $listed = $entries | Where-Object {
            [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -ieq $Dir.TrimEnd('\')
        }
        if ($listed) { return $false }
        $key.SetValue("Path", (@($Dir) + $entries) -join ';', [Microsoft.Win32.RegistryValueKind]::ExpandString)
    } finally {
        $key.Dispose()
    }
    Publish-EnvironmentChange
    return $true
}

# WM_SETTINGCHANGE, so Explorer and the programs it starts read the new Path.
function Publish-EnvironmentChange {
    if (-not ("Loopherd.Environment" -as [type])) {
        Add-Type -Namespace Loopherd -Name Environment -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
public static extern System.IntPtr SendMessageTimeout(System.IntPtr hWnd, uint msg, System.UIntPtr wParam, string lParam, uint flags, uint timeout, out System.UIntPtr result);
'@
    }
    $result = [UIntPtr]::Zero
    [Loopherd.Environment]::SendMessageTimeout([IntPtr]0xffff, 0x1a, [UIntPtr]::Zero, "Environment", 2, 1000, [ref]$result) | Out-Null
}

function Get-ConfigDir {
    if ($env:LOOPHERD_CONFIG_DIR) { return $env:LOOPHERD_CONFIG_DIR }
    if ($env:XDG_CONFIG_HOME) { return Join-Path $env:XDG_CONFIG_HOME "loopherd" }
    return Join-Path $env:APPDATA "loopherd"
}

function Save-InstallRecord([string]$Tag) {
    if ($env:LOOPHERD_RELEASE_BASE -or -not $Tag) { return }
    $config = Get-ConfigDir
    $record = Join-Path $config "install.toml"
    try {
        New-Item -ItemType Directory -Force -Path $config | Out-Null
        [IO.File]::WriteAllText("$record.tmp", "kind = `"release`"`ntag = `"$Tag`"`n")
        Move-Item -LiteralPath "$record.tmp" -Destination $record -Force
    } catch {
        # An older record left behind would have update act on the wrong install.
        Remove-Item -LiteralPath $record -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $record) {
            Say "couldn't record the install in $record, which still names an earlier install that loopherd update would act on; fix the permissions on $config and run this installer again"
        } else {
            Say "couldn't record the install in $record; loopherd update will refuse"
        }
    }
}

# Git Bash by absolute path, never a bare bash, which may be WSL's.
function Find-GitBash {
    $candidates = @($env:CLAUDE_CODE_GIT_BASH_PATH)
    foreach ($hive in "HKCU:", "HKLM:") {
        $installed = Get-ItemProperty -Path "$hive\Software\GitForWindows" -Name InstallPath -ErrorAction SilentlyContinue
        if ($installed) { $candidates += Join-Path $installed.InstallPath "bin\bash.exe" }
    }
    $git = Get-Command git.exe -ErrorAction SilentlyContinue
    if ($git) {
        # git.exe sits in Git\cmd, Git\bin or Git\mingw64\bin.
        $parent = Split-Path -Parent (Split-Path -Parent $git.Source)
        $candidates += Join-Path $parent "bin\bash.exe"
        $candidates += Join-Path (Split-Path -Parent $parent) "bin\bash.exe"
    }
    $candidates += "C:\Program Files\Git\bin\bash.exe"
    $system32 = [Environment]::GetFolderPath("System")
    return $candidates |
        Where-Object {
            $_ -and [IO.Path]::IsPathRooted($_) -and (Test-Path -LiteralPath $_ -PathType Leaf) -and
                -not (Split-Path -Parent $_).TrimEnd('\').Equals($system32, [StringComparison]::OrdinalIgnoreCase)
        } |
        Select-Object -First 1
}

# $PluginInstalled turns true when loopherd's herdr plugin is installed once the offers end.
# The offers write each extra's outcome to $Summary, for loopherd install-summary.
# $Sections is set, for setup, to asked once the offers ran, or to the tool they lacked.
function Invoke-Extras([string]$Release, [string]$What, [string]$Tag, [string]$Loopherd, [ref]$PluginInstalled, [string]$Summary, [ref]$Sections) {
    $updating = $env:LOOPHERD_UPDATE -eq "1"
    if ($What -eq "splash" -and ($env:LOOPHERD_NO_SPLASH -eq "1" -or $updating)) { return }
    $extras = Join-Path $Release "scripts\install-extras"
    if (-not (Test-Path -LiteralPath $extras -PathType Leaf)) { return }
    $bash = Find-GitBash
    if (-not $bash) {
        if ($What -ne "splash") {
            Say "skipped the extras: they need Git Bash (Git for Windows)"
            if (-not $updating) { $Sections.Value = "Git Bash (Git for Windows)" }
        }
        return
    }
    $slashed = { param([string]$Path) $Path -replace '\\', '/' }
    # Git Bash may take HOME from HOMEDRIVE; loopherd's hooks and skill go under USERPROFILE.
    $home_before = $env:HOME
    $env:HOME = $env:USERPROFILE
    try {
        if ($What -eq "splash") {
            & $bash (& $slashed $extras) splash
        } elseif ($updating) {
            & $bash (& $slashed $extras) offers update update no no update (& $slashed $Loopherd)
            if ($LASTEXITCODE -ne 0) { Say "an extra failed to update (said above); the rest of the install is unaffected" }
        } else {
            $env:LOOPHERD_EXTRAS_NO_TERMINAL = "run this installer again in a terminal to be asked"
            $env:LOOPHERD_EXTRAS_RELEASE = $Tag
            $mark = Join-Path ([IO.Path]::GetTempPath()) "loopherd-plugin-$([Guid]::NewGuid().ToString('N'))"
            $env:LOOPHERD_EXTRAS_PLUGIN_MARK = & $slashed $mark
            $env:LOOPHERD_EXTRAS_SUMMARY = & $slashed $Summary
            $Sections.Value = "asked"
            try {
                & $bash (& $slashed $extras) offers ask ask ask ask ask (& $slashed $Loopherd)
                if ($LASTEXITCODE -ne 0) { Say "an extra failed to install (said above); the rest of the install is unaffected" }
                $PluginInstalled.Value = Test-Path -LiteralPath $mark
            } finally {
                Remove-Item Env:LOOPHERD_EXTRAS_NO_TERMINAL, Env:LOOPHERD_EXTRAS_RELEASE, Env:LOOPHERD_EXTRAS_PLUGIN_MARK, Env:LOOPHERD_EXTRAS_SUMMARY -ErrorAction SilentlyContinue
                Remove-Item -LiteralPath $mark -Force -ErrorAction SilentlyContinue
            }
        }
    } finally {
        $env:HOME = $home_before
    }
}

# False for a release from before --skip-lead-defaults, which refuses it as a
# usage error, exit 2; --help finds that out without running setup.
function Test-SkipLeadDefaults([string]$Loopherd) {
    # Under Stop, Windows PowerShell throws on a native command's redirected stderr.
    $ErrorActionPreference = "Continue"
    & $Loopherd setup --skip-lead-defaults --help 2>&1 | Out-Null
    return $LASTEXITCODE -ne 2
}

# False for a release from before install-summary, which refuses it as a usage
# error, exit 2.
function Test-InstallSummary([string]$Loopherd) {
    # As in Test-SkipLeadDefaults.
    $ErrorActionPreference = "Continue"
    & $Loopherd install-summary --help 2>&1 | Out-Null
    return $LASTEXITCODE -ne 2
}

function Install-Loopherd {
    if ($env:OS -ne "Windows_NT") { Fail "install.ps1 is for Windows; use install.sh on Linux or macOS" }
    if ($env:LOOPHERD_UPDATE -eq "1") {
        Say "updating without offering the extras (LOOPHERD_UPDATE=1); for a fresh install's offers, run without it"
    }
    $base = if ($env:LOOPHERD_RELEASE_BASE) { $env:LOOPHERD_RELEASE_BASE } else { "https://github.com/junderdo/loopherd/releases" }
    $version = if ($env:LOOPHERD_VERSION) { $env:LOOPHERD_VERSION } else { $releaseTag }
    if ($version) { Assert-Tag $version "LOOPHERD_VERSION" }
    $url = if (-not $version) { "$base/latest/download" } else { "$base/download/v$($version.TrimStart('v'))" }

    $work = Join-Path ([IO.Path]::GetTempPath()) "loopherd-install-$([Guid]::NewGuid().ToString('N'))"
    New-Item -ItemType Directory -Path $work | Out-Null
    try {
        Say "downloading $zip from $url"
        Get-Download "$url/$zip" (Join-Path $work $zip)
        Get-Download "$url/SHA256SUMS" (Join-Path $work "SHA256SUMS")
        Test-Checksum $work $zip

        $root = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA "Programs\loopherd"))
        New-Item -ItemType Directory -Force -Path $root | Out-Null
        Get-ChildItem -LiteralPath $root -Directory -Force |
            Where-Object { $_.Name.StartsWith(".old.") -or $_.Name.StartsWith(".new.") } |
            Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
        # Unpacked beside the releases, so putting it in place is a move on one volume.
        $fresh = New-Aside (Join-Path $root "x") "new"
        try {
            Add-Type -AssemblyName System.IO.Compression.FileSystem
            [IO.Compression.ZipFile]::ExtractToDirectory((Join-Path $work $zip), $fresh)
        } catch {
            Fail "could not unpack ${zip}: $_"
        }
        $exe = Join-Path $fresh "loopherd.exe"
        if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { Fail "$zip holds no loopherd.exe" }

        $tag = $version
        if (-not $tag) { $tag = @((& $exe --version) -split ' ')[-1] }
        if (-not $tag) { Fail "loopherd.exe in $zip doesn't say its version" }
        Assert-Tag $tag "loopherd.exe --version in $zip"
        $tag = "v$($tag.TrimStart('v'))"
        Invoke-Extras $fresh "splash" $tag ""

        $release = [IO.Path]::GetFullPath((Join-Path $root $tag))
        if ((Split-Path -Parent $release) -ne $root) { Fail "release folder $release isn't directly under $root; installed nothing" }
        $bin = Join-Path $root "bin"
        Set-Release $fresh $release
        $before = Get-Junction $bin
        $before = if ($before) { @($before.Target)[0] } else { $null }
        if ($before -and -not (Test-Path -LiteralPath $before)) { $before = $null }
        Set-Junction $bin $release
        $loopherd = Join-Path $bin "loopherd.exe"
        # Through bin, so the hooks call bin's loopherd.exe; until they are in, nothing else changes.
        # A program that can't start throws, rather than setting an exit code.
        try {
            & $loopherd install-hook
        } catch {
            Set-Junction $bin $before
            Fail "loopherd.exe couldn't start, so bin and the Path are as they were and no older release was removed: $_"
        }
        if ($LASTEXITCODE -ne 0) {
            Set-Junction $bin $before
            Fail "loopherd install-hook failed (said above), so bin and the Path are as they were and no older release was removed"
        }
        Say "installed $loopherd"
        $pathAdded = Add-UserPath $bin
        if ($pathAdded) { Say "added $bin to your Path; open a new terminal to run loopherd by name" }
        if (-not (($env:Path -split ';') -contains $bin)) { $env:Path = "$bin;$env:Path" }
        # A release that stays fails the install only once the rest of it is done.
        $stuck = @(Get-ChildItem -LiteralPath $root -Directory -Force |
            Where-Object { $_.Name -notin @($tag, "bin") -and -not $_.Name.StartsWith(".") } |
            ForEach-Object { Remove-Unused $_.FullName })
        $pluginInstalled = $false
        $summary = Join-Path $work "extras-summary"
        $sections = ""
        Invoke-Extras $release "offers" $tag $loopherd ([ref]$pluginInstalled) $summary ([ref]$sections)
        if ($pathAdded -and $pluginInstalled) {
            Say "restart herdr's server from a terminal opened after the install: a server or terminal already running keeps its old Path, and loopherd's herdr plugin can't run loopherd until the server has the new one"
        }
        # Only once the hooks are in, so a failed install leaves the old record and update retries it.
        Save-InstallRecord $tag
        $skipLeadDefaults = Test-SkipLeadDefaults $loopherd
        # Setup uses it only on a terminal; a release from before the sections ignores it.
        $env:LOOPHERD_INSTALL_SECTIONS = $sections
        try {
            if ($skipLeadDefaults) { & $loopherd setup --skip-lead-defaults } else { & $loopherd setup }
            $setupCode = $LASTEXITCODE
        } finally {
            Remove-Item Env:LOOPHERD_INSTALL_SECTIONS -ErrorAction SilentlyContinue
        }
        if ($env:LOOPHERD_SETUP_RC) { [IO.File]::WriteAllText($env:LOOPHERD_SETUP_RC, "$setupCode") }
        if ($setupCode -ne 0) { Say "setup failed; run loopherd setup once config.toml is fixed" }

        foreach ($tool in "herdr", "claude") {
            if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
                Say "warning: $tool isn't on PATH; loopherd needs it to run a herd"
            }
        }
        # Without Git Bash or under an update no offer ran, so the summary says none were offered.
        if (Test-InstallSummary $loopherd) {
            & $loopherd install-summary --binary $loopherd --release $tag --extras $summary
            if ($LASTEXITCODE -ne 0) { Say "couldn't print the summary" }
        }
        Write-Host ""
        # herdr may not be started yet, so a doctor failure is shown but doesn't fail the install.
        & $loopherd doctor
        Write-Host ""
        Write-Host "Next: loopherd start"
        $global:LASTEXITCODE = 0
        if ($stuck) { Fail "installed $tag, but $($stuck -join '; ')" }
    } finally {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
        if ((Test-Path variable:fresh) -and $fresh -and (Test-Path -LiteralPath $fresh)) {
            Remove-Item -LiteralPath $fresh -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

# Called on the last line, so `irm | iex` runs nothing from a cut-off download.
Install-Loopherd
}
