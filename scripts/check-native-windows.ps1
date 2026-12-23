# Native pwsh, packaged CLI only. Keep the fixture out of the release checkout.
param([switch]$Consumer, [switch]$CargoOwned)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repo = (Resolve-Path "$PSScriptRoot/..").Path
$bin = $env:KIRI_TOOL_BIN
if ($Consumer) {
    Write-Host 'Probe started.'
    $bin = "$PSScriptRoot\toolchain\bin"
    $env:USERPROFILE = [Environment]::GetFolderPath('UserProfile')
    $env:LOCALAPPDATA = [Environment]::GetFolderPath('LocalApplicationData')
    $env:APPDATA = [Environment]::GetFolderPath('ApplicationData')
    $env:TEMP = $env:TMP = "$env:LOCALAPPDATA\Temp"
    [IO.Directory]::CreateDirectory($env:TEMP) | Out-Null
}
$cargo = Join-Path $bin cargo.exe
if ((& "$bin/rustc.exe" -Vv) -notcontains 'host: x86_64-pc-windows-msvc') { throw 'not native x64 MSVC' }
$env:PATH = "$bin;$env:PATH"
$env:CARGO_NET_OFFLINE = 'true'
$base = Join-Path $env:USERPROFILE ("Kiri acceptance " + [guid]::NewGuid())
New-Item -ItemType Directory $base | Out-Null
$cache = "$base\private cache"
$project = "$base\workspace edit"
function Put($name, $value) { [IO.File]::WriteAllText($name, $value) }
function Probe([string]$store, [string[]]$options, [int]$code, [string[]]$required, [switch]$Refusal) {
    $PSNativeCommandUseErrorActionPreference = $false
    $mode = @()
    if ($CargoOwned) { $mode = @('--cargo-owned') }
    $lines = @(& $cargo kiri local @mode $store @options 2>&1 | ForEach-Object { "$_" })
    $actual = $LASTEXITCODE
    $log = $lines -join "`n"
    Write-Host $log
    if ($Refusal) {
        if (!$actual -or $log -match '(?m)^KIRI local .*target=') { throw 'expected refusal before target selection' }
    } elseif ($actual -ne $code) { throw "expected exit $code; got $actual" }
    foreach ($pattern in $required) { if ($log -notmatch $pattern) { throw "missing $pattern" } }
}
try {
    if (!$Consumer) {
        Set-Location $repo
        & $cargo package --locked --offline --no-verify --target-dir "$base\pkg"
        $archive = @(Get-ChildItem "$base\pkg\package\*.crate")
        if ($archive.Count -ne 1) { throw 'expected one .crate' }
        $extract = New-Item -ItemType Directory "$base\archive"
        tar.exe -xf $archive[0].FullName -C $extract.FullName
        $source = Join-Path $extract.FullName $archive[0].BaseName
        Set-Location $base
        & $cargo install --locked --offline --path $source --root "$base\install" --target-dir "$base\install target"
        # Test the installed tool from a copy outside this checkout.
        $stage = "$base\stage"
        New-Item -ItemType Directory $stage | Out-Null
        Copy-Item (Split-Path $bin) "$stage\toolchain" -Recurse
        Copy-Item "$base\install\bin" "$stage\installed" -Recurse
        Copy-Item $PSCommandPath "$stage\probe.ps1"
        $probe = @('-NoProfile','-NonInteractive','-File',"$stage\probe.ps1",'-Consumer')
        if ($CargoOwned) {
            & "$bin/rustc.exe" --edition=2021 "$PSScriptRoot\native-member-edit.rs" -o "$stage\member-edit.exe"
            $probe += '-CargoOwned'
        }
        Set-Location $stage
        & (Get-Process -Id $PID).Path @probe
        return
    }
    $installed = "$PSScriptRoot\installed\cargo-kiri.exe"
    $env:PATH = "$bin;$PSScriptRoot\installed;$env:SystemRoot\System32;$env:SystemRoot"
    if ((Get-Command cargo-kiri.exe).Source -ne $installed) { throw 'wrong CLI' }
    $env:CARGO_HOME = (New-Item -ItemType Directory "$base\consumer home").FullName
    $env:HOME = $env:USERPROFILE
    New-Item -ItemType Directory $cache, "$project\src" | Out-Null
    Set-Location $project
    if ($CargoOwned) {
        $opts = @('test','-p','app','--test','contract','--verbose')
        & "$PSScriptRoot\member-edit.exe" $cache $base
    } else {
        Put "$project\Cargo.toml" "[package]`nname='winprobe'`nversion='0.1.0'`nedition='2021'`n"
        $test = '#[test] fn runtime_input() { assert_eq!(std::fs::read_to_string("input").unwrap(), "pass"); }'
        $test += ' #[test] fn no_inherited_linker_search() { assert_ne!(std::env::var("LIB").as_deref(), Ok("KIRI_CALLER_LIB")); }'
        Put "$project\src\lib.rs" $test
        $opts = @('test','--lib','--verbose')
        Put "$project\input" 'pass'

        # First show that plain Cargo finds the MSVC linker and SDK here. Use the same staged Cargo, PATH and fixture,
        # but a sibling checkout so Cargo.lock and target never prime Kiri's probe.
        $control = "$base\plain Cargo control"
        Copy-Item -LiteralPath $project -Destination $control -Recurse
        Push-Location -LiteralPath $control
        try {
            Write-Host 'Plain Cargo link-and-run control started.'
            $PSNativeCommandUseErrorActionPreference = $false
            $output = @(& $cargo @opts --offline 2>&1 | ForEach-Object { "$_" })
            $status = $LASTEXITCODE
            $output | ForEach-Object { Write-Host $_ }
            if ($status -ne 0 -or $output -notcontains 'test runtime_input ... ok') {
                throw "Plain Cargo did not link and run runtime_input (exit $status); Kiri not tested."
            }
            Write-Host 'Plain Cargo linked and ran runtime_input; testing Kiri next.'
        } finally {
            $PSNativeCommandUseErrorActionPreference = $true
            Pop-Location
        }

        $env:LIB = 'KIRI_CALLER_LIB'
        try {
            Probe $cache $opts 0 @('(?m)^KIRI local cold target=', 'test runtime_input \.\.\. ok', 'test no_inherited_linker_search \.\.\. ok')
        } finally { Remove-Item Env:LIB }
        Put "$project\input" 'fail'
        Probe $cache $opts 101 @('(?m)^KIRI local retained target=', '(?m)^\s*Fresh winprobe v', 'test runtime_input \.\.\. FAILED')
        Put "$project\input" 'pass'
        Probe $cache $opts 0 @('(?m)^KIRI local retained target=', '(?m)^\s*Fresh winprobe v', 'test runtime_input \.\.\. ok')
        Put "$project\src\lib.rs" ($test + "`n#[test] fn workspace_edit() {}")
        Probe $cache $opts 0 @('(?m)^KIRI local cold target=', 'test workspace_edit \.\.\. ok')
    }

    Probe ($project.ToUpperInvariant()) $opts 0 @('outside checkout') -Refusal
    $savedPath = $env:PATH
    $fakeBin = (New-Item -ItemType Directory "$base\fake tools").FullName
    Put "$fakeBin\rustc.cmd" 'exit /b 99'
    $env:PATH = "$fakeBin;$savedPath"
    try { Probe $cache $opts 0 @('direct native toolchain') -Refusal } finally { $env:PATH = $savedPath }
    $env:RUSTC_WRAPPER = 'forbidden.exe'
    try { Probe $cache $opts 0 @('override') -Refusal } finally { Remove-Item Env:RUSTC_WRAPPER }
    Write-Host 'Native Windows packaged install, real tests, edit and refusal controls passed.'
} finally {
    Set-Location $repo
    Remove-Item -LiteralPath $base -Recurse -Force
}
