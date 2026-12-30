# Builds everything and puts the setup program into the folder "dist":  .\package.ps1
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
# Programs contain the paths of their source files for error messages. Those would show the name of whoever builds
# them. This replaces the flags in .cargo\config.toml, so the first two are repeated here.
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$flags = '-C', 'target-feature=+crt-static', "--remap-path-prefix=$cargo=cargo", "--remap-path-prefix=$PSScriptRoot=rustyseek"
$before = $env:CARGO_ENCODED_RUSTFLAGS
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
$env:RUSTYSEEK_PROGRAMS = Join-Path $PSScriptRoot 'target\release'
try {
    cargo build --release --locked -p rustyseek-app -p rustyseek-service
    if ($LASTEXITCODE -ne 0) { exit 1 }
    cargo build --release --locked -p rustyseek-setup
    if ($LASTEXITCODE -ne 0) { exit 1 }
} finally {
    Remove-Item Env:RUSTYSEEK_PROGRAMS
    $env:CARGO_ENCODED_RUSTFLAGS = $before
}
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\rustyseek-setup.exe dist
Get-Item dist\rustyseek-setup.exe | ForEach-Object { '{0}, {1:N1} MB' -f $_.FullName, ($_.Length / 1MB) }
(Get-FileHash dist\rustyseek-setup.exe).Hash
