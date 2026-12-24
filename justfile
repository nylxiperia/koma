set shell := ["powershell.exe", "-NoProfile", "-Command"]

# Build the tiny HLSL compiler shim wrapping system D3DCompiler_47.dll
shim:
    if (-not (Test-Path 'tools/fxc_shim.exe')) { clang -O2 -Wall -Wextra tools/fxc_shim.c -ld3dcompiler_47 -o tools/fxc_shim.exe }

check: shim
    cargo check --workspace --all-targets --message-format=short

test:
    cargo nextest run -p koma-core -p koma-storage -p koma-imaging

clippy: shim
    cargo clippy --workspace --all-targets -- -D warnings

run: shim
    cargo run -p koma-app

smoke: shim
    cargo run -p koma-app -- --smoke
