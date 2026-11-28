# Builds a release and collects everything needed to run it into dist\TubeBrowser.
#
# `cargo run` works without this. A packaged copy is needed on the GNU toolchain
# because it links WebView2's loader dynamically, so WebView2Loader.dll has to
# sit next to the exe (the MSVC toolchain links the loader statically).

$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

# cargo reports where it put things as JSON lines on stdout.
$messages = cargo build --release --message-format=json | ForEach-Object { $_ | ConvertFrom-Json }
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

$exe = $messages |
    Where-Object { $_.reason -eq 'compiler-artifact' -and $_.executable } |
    Select-Object -Last 1 -ExpandProperty executable
if (-not $exe) { throw 'cargo did not report an executable' }

$dist = Join-Path $PSScriptRoot 'dist\TubeBrowser'
New-Item -ItemType Directory -Force $dist | Out-Null
Copy-Item $exe (Join-Path $dist 'TubeBrowser.exe') -Force

if ((rustc -vV | Select-String '^host:') -match '-gnu') {
    # webview2-com-sys unpacks the loader for the target architecture into its
    # build output and adds that directory to the linker search path.
    $loaderDir = $messages |
        Where-Object { $_.reason -eq 'build-script-executed' -and $_.package_id -match 'webview2-com-sys' } |
        ForEach-Object { $_.linked_paths } |
        ForEach-Object { $_ -replace '^native=', '' } |
        Where-Object { Test-Path (Join-Path $_ 'WebView2Loader.dll') } |
        Select-Object -First 1
    if (-not $loaderDir) { throw 'WebView2Loader.dll not found in the build output' }
    Copy-Item (Join-Path $loaderDir 'WebView2Loader.dll') $dist -Force
}

Write-Host "Packaged into $dist"
Get-ChildItem $dist | ForEach-Object { Write-Host ("  {0}  {1:N0} bytes" -f $_.Name, $_.Length) }
