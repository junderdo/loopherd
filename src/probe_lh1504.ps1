# Temporary (LH-1504): what git and git-lfs do under each hooks-off value.
$ErrorActionPreference = 'Continue'
$root = Join-Path $env:PROBE_DIR probe
New-Item -ItemType Directory $root | Out-Null
git --version; git lfs version; [Environment]::OSVersion.VersionString
git config --global user.name t; git config --global user.email t@t
git config --global init.defaultBranch main; git config --global core.autocrlf false
git config --global advice.detachedHead false
Set-Content "$root\hook.cs" 'class H { static void Main() { var e = System.Environment.GetEnvironmentVariable("RAN"); System.IO.File.AppendAllText(e, System.IO.Path.GetFileName(System.Reflection.Assembly.GetExecutingAssembly().Location) + " "); } }'
& C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe /nologo /out:$root\hook.exe $root\hook.cs
$exes = 'pre-commit','prepare-commit-msg','commit-msg','post-commit','post-checkout','reference-transaction','post-index-change'
function Files($dir) { [IO.Directory]::EnumerateFiles("\\?\$dir", '*', 'AllDirectories') | Where-Object { $_ -notmatch '\\\.git(\\|$)' } | Sort-Object }
$cases = [ordered]@{
  'commit'          = @('commit','--allow-empty','-qm','x')
  'path checkout'   = @('checkout','-q','--','a.bin')
  'reset --hard'    = @('reset','-q','--hard')
  'branch checkout' = @('checkout','-q','ahead')
  'ff merge'        = @('merge','-q','--ff-only','ahead')
  'worktree add'    = @('worktree','add','-q','--detach','@OUT','ahead')
  'clone'           = @('clone','-q','@REPO','@OUT')
  'lfs install'     = @('lfs','install','--local')
  'lfs update'      = @('lfs','update')
}
$n = 0
foreach ($value in 'NUL', '\\.\NUL') {
  Write-Output "=== core.hooksPath=$value"
  foreach ($name in $cases.Keys) {
    $n++; $repo = "$root\r$n"; $out = "$root\o$n"; $env:RAN = "$root\ran$n"
    git init -q $repo
    Set-Content "$repo\.gitattributes" '*.bin filter=lfs diff=lfs merge=lfs -text'
    Set-Content "$repo\a.bin" 'one'; git -C $repo add . ; git -C $repo commit -qm one
    git -C $repo checkout -q -b ahead; Set-Content "$repo\a.bin" 'two'; git -C $repo commit -qam two
    git -C $repo checkout -q main
    git -C $repo config core.protectNTFS false
    Get-ChildItem "$repo\.git\hooks" | Remove-Item
    [IO.Directory]::CreateDirectory("\\?\$repo\NUL") | Out-Null
    foreach ($h in $exes) { [IO.File]::Copy("$root\hook.exe", "\\?\$repo\NUL\$h.exe") }
    [IO.File]::WriteAllText("\\?\$repo\NUL\post-merge", "#!/bin/sh`nprintf 'post-merge-script ' >> `"`$RAN`"`n")
    if ($name -in 'path checkout', 'reset --hard') { [IO.File]::Delete("$repo\a.bin") }
    $before = Files $repo
    $cmd = $cases[$name] | ForEach-Object { $_.Replace('@OUT', $out).Replace('@REPO', $repo) }
    $err = git -C $repo -c "core.hooksPath=$value" @cmd 2>&1 | Out-String
    $code = $LASTEXITCODE
    $new = Files $repo | Where-Object { $_ -notin $before -and $_ -notlike '*\a.bin' }
    $tree = if (Test-Path $out) { $out } else { $repo }
    $asset = if (Test-Path "$tree\a.bin") { (Get-Content "$tree\a.bin" -TotalCount 1) } else { 'missing' }
    $ran = if (Test-Path $env:RAN) { Get-Content $env:RAN -Raw } else { 'none' }
    $stock = (Get-ChildItem "$repo\.git\hooks" -ErrorAction SilentlyContinue).Name -join ','
    Write-Output ("{0,-16} exit={1} hooks-ran=[{2}] a.bin=[{3}] new-outside-.git=[{4}] .git/hooks=[{5}]" -f $name, $code, "$ran".Trim(), $asset, ($new -join ','), $stock)
    if ($err.Trim()) { Write-Output "    $($err.Trim())" }
  }
}
exit 0
