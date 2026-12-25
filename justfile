set shell := ["pwsh.exe", "-NoProfile", "-Command"]

export LIBCLANG_PATH := env("LIBCLANG_PATH", env("LOCALAPPDATA") / "libclang")

# Build the tiny HLSL compiler shim wrapping system D3DCompiler_47.dll
shim:
    if (-not (Test-Path 'tools/fxc_shim.exe')) { clang -O2 -Wall -Wextra tools/fxc_shim.c -ld3dcompiler_47 -o tools/fxc_shim.exe }

check: shim
    cargo check --workspace --all-targets --message-format=short

test: shim
    cargo nextest run --workspace

clippy: shim
    cargo clippy --workspace --all-targets -- -D warnings

run: shim
    cargo run -p koma-app

smoke: shim
    cargo run -p koma-app -- --smoke

smoke-shot dir="target/smoke-screenshots": shim
    cargo run -p koma-app -- --smoke --screenshot "{{dir}}"

release: shim
    cargo build --release -p koma-app

package: release
    $ver = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value; iscc "/DAppVersion=$ver" packaging/koma.iss

install: package
    $ver = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value; $setup = "target/installer/Koma-Setup-$ver.exe"; Start-Process -FilePath $setup -ArgumentList '/VERYSILENT','/NORESTART','/CLOSEAPPLICATIONS' -Wait
