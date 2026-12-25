#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "$0")"
export PATH="$HOME/.blood/bin:$PATH"
export WGPU_PREFIX=${WGPU_PREFIX:-"$HOME/.local/wgpu-native"}
export BLOOD_CC="$PWD/panel/wgpu-cc"
if ! command -v blood >/dev/null || [[ ! -r $WGPU_PREFIX/include/webgpu/wgpu.h || ! -r $WGPU_PREFIX/lib/libwgpu_native.so ]]; then
    echo 'Install Blood 0.0.23 and wgpu-native v29 first (see README.md).' >&2
    exit 1
fi
out=$(realpath -m "${CARGO_TARGET_DIR:-target}/release")
mkdir -p "$out"
cd panel
blood pkg fetch
blood check
blood lint
# Blood 0.0.23 confines external native dependencies to system header roots.
# Build the pinned UI as a local workspace member for user-local WebGPU.
work="$out/../blood-ui"
mkdir -p "$work/panel"
revision=$(awk -F'"' '/commit:/ {print $2; exit}' package.lock)
if [[ ! -d $work/pkg || $(cat "$work/revision" 2>/dev/null || :) != "$revision" ]]; then
    repo=$(mktemp -d)
    trap 'rm -rf -- "$repo"' EXIT
    git -C "$repo" init -q
    git -C "$repo" fetch -q --depth 1 --filter=blob:none https://github.com/anomalyco/blood.git "$revision"
    git -C "$repo" archive "$revision" pkg/abi pkg/ui pkg/verify | tar -xf - -C "$work"
    echo "$revision" > "$work/revision"
fi
cat > "$work/workspace.blood" <<'EOF'
Workspace {
    toolchain: "0.0.23"
    members: ["panel", "pkg/abi", "pkg/ui", "pkg/ui/authority", "pkg/ui/doc", "pkg/ui/handoff", "pkg/ui/render_plan", "pkg/ui/tokens", "pkg/verify"]
}
EOF
sed -e '/toolchain:/d' -e 's/, source: .Blood//' -e 's/, allow_callbacks: \[.*\]//' package.blood > "$work/panel/package.blood"
for src in *.blood; do
    [[ $src == package.blood ]] || cp "$src" "$work/panel/"
done
cd "$work"
blood build facecam.main -o "$out/elgato-facecam"
