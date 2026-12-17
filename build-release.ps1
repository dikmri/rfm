$ErrorActionPreference = 'Stop'
$target = Join-Path $PSScriptRoot 'target'
$flags = $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS
Push-Location $PSScriptRoot
try {
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
    cargo +1.88.0 build --locked --release --target x86_64-pc-windows-msvc --target-dir $target
    if ($LASTEXITCODE -ne 0) { throw "Release build failed ($LASTEXITCODE)" }

    $source = Join-Path $target 'x86_64-pc-windows-msvc\release\rfm.exe'
    $dir = Join-Path $target 'release'
    [void][IO.Directory]::CreateDirectory($dir)
    $destination = Join-Path $dir 'rfm.exe'
    # Replace the directory entry, not a possible hard link to Cargo's cached binary.
    $temp = Join-Path $dir ([IO.Path]::GetRandomFileName())
    try {
        [IO.File]::Copy($source, $temp)
        if ([IO.File]::Exists($destination)) {
            [IO.File]::Replace($temp, $destination, [System.Management.Automation.Language.NullString]::Value)
        } else {
            [IO.File]::Move($temp, $destination)
        }
    } finally {
        [IO.File]::Delete($temp)
    }
    Write-Output "Updated: $destination"
} finally {
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = $flags
    Pop-Location
}
