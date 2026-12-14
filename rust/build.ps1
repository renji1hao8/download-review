param([switch]$Offline, [switch]$Test)

$ErrorActionPreference = 'Stop'
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
$output = Join-Path $PSScriptRoot 'target-release'
$localTools = Join-Path (Split-Path $PSScriptRoot) '.rust-dev'
$localCargo = Join-Path $localTools 'cargo/bin/cargo.exe'
if (Test-Path -LiteralPath $localCargo) {
    $cargo = $localCargo
    $env:RUSTUP_HOME = Join-Path $localTools 'rustup'
    $env:CARGO_HOME = Join-Path $localTools 'cargo'
} else {
    $cargo = (Get-Command cargo.exe -ErrorAction Stop).Source
}

$options = @('--manifest-path', $manifest, '--locked')
if ($Offline) { $options += '--offline' }
& $cargo build @options --release --target-dir $output --jobs 6
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# The Windows GNU build dynamically links the Microsoft WebView2 loader.
$loaderPaths = @(
    (Join-Path $output 'release/build/webview2-com-sys/*/out/x64/WebView2Loader.dll')
    (Join-Path $output 'release/build/webview2-com-sys-*/out/x64/WebView2Loader.dll')
)
$loader = Get-ChildItem -Path $loaderPaths -File -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $loader) { throw '构建完成，但找不到 WebView2Loader.dll。' }
Copy-Item -LiteralPath $loader.FullName -Destination (Join-Path $output 'release/WebView2Loader.dll') -Force
if ($Test) {
    $env:PATH = (Join-Path $output 'release') + [IO.Path]::PathSeparator + $env:PATH
    & $cargo test @options --release --target-dir $output --lib
    exit $LASTEXITCODE
}
