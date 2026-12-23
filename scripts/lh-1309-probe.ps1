# Temporary: runs the share test as a non-admin user on the CI runner. Reverted before review.
param([string]$Exe)
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw 'only for the throwaway CI runner' }
$prefix = 'worktree::windows_tests::'
$tests = [ordered]@{ before = 'lh_1309_probe_share_test_before'; after = 'git_runs_in_a_repo_reached_through_a_share' }
New-Item -ItemType Directory C:\probe\tmp -Force | Out-Null
Copy-Item $Exe C:\probe\t.exe
$plain = [guid]::NewGuid().ToString() + 'aA1!'
$pw = ConvertTo-SecureString $plain -AsPlainText -Force
New-LocalUser probe -Password $pw | Out-Null
Add-LocalGroupMember Users probe -ErrorAction SilentlyContinue
icacls C:\probe /grant 'probe:(OI)(CI)F' /T | Out-Null
$cred = New-Object pscredential 'probe', $pw
$git = Split-Path (Get-Command git).Source
foreach ($v in $tests.Keys) {
  $log = "C:\probe\$v.log"
  Set-Content "C:\probe\$v.cmd" @"
@echo off
set CI=
set TEMP=C:\probe\tmp
set TMP=C:\probe\tmp
set PATH=$git;C:\Windows\System32;C:\Windows
whoami > $log
C:\probe\t.exe --exact $prefix$($tests[$v]) --nocapture --include-ignored >> $log 2>&1
echo exit %ERRORLEVEL% >> $log
"@
  Start-Process C:\Windows\System32\cmd.exe -ArgumentList '/c', "C:\probe\$v.cmd" -Credential $cred -LoadUserProfile -WorkingDirectory C:\probe -Wait
  "=== non-admin, $v"; Get-Content $log
}
$ErrorActionPreference = 'Continue'
$ci = $env:CI
function Run($title, $v) { "=== $title, $v"; & C:\probe\t.exe --exact "$prefix$($tests[$v])" --nocapture --include-ignored 2>&1 | Out-String; "exit $LASTEXITCODE" }
$env:CI = $null; $env:GIT_CONFIG_NOSYSTEM = '1'; $env:GIT_CONFIG_GLOBAL = 'NUL'
Run 'admin without safe.directory' before
Run 'admin without safe.directory' after
$env:CI = $ci
Run 'admin without safe.directory, CI set' after
$env:GIT_CONFIG_NOSYSTEM = $null; $env:GIT_CONFIG_GLOBAL = $null
'=== admin share access rule'
$raw = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\LanmanServer\DefaultSecurity').SrvsvcShareAdminConnect
if ($raw) { (New-Object System.Security.AccessControl.RawSecurityDescriptor ([byte[]]$raw), 0).GetSddlForm('All') } else { 'no SrvsvcShareAdminConnect value' }
net localgroup Administrators 2>&1 | Out-String
net share 'C$' /delete /y 2>&1 | Out-String
$env:CI = $null
Run 'share turned off' before
Run 'share turned off' after
$env:CI = $ci
Run 'share turned off, CI set' after
