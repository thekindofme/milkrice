#!/usr/bin/env bash
# Source this on Linux when the build can't download ONNX Runtime itself (sandboxes that
# block cdn.pyke.io): it fetches the same runtime from PyPI and points the `ort` crate at it.
#
#   source scripts/checks/linux-env.sh && scripts/check.sh
#
# GitHub's Linux runners don't need it. The version must match what ort-sys expects; when
# `cargo build` complains about a version mismatch after an `ort` upgrade, update it here.
ORT_VERSION=1.24.2

_ort_dir="${XDG_CACHE_HOME:-$HOME/.cache}/milkrice-ort-$ORT_VERSION"
if [ ! -f "$_ort_dir/libonnxruntime.so" ]; then
  mkdir -p "$_ort_dir/wheel"
  python3 -m pip download --quiet --no-deps --only-binary=:all: \
    --dest "$_ort_dir/wheel" "onnxruntime==$ORT_VERSION" || return 1 2>/dev/null || exit 1
  python3 - "$_ort_dir" <<'PY'
import glob, sys, zipfile
out = sys.argv[1]
with zipfile.ZipFile(glob.glob(f"{out}/wheel/*.whl")[0]) as z:
    for name in z.namelist():
        if name.startswith("onnxruntime/capi/libonnxruntime") and ".so" in name:
            data = z.read(name)
            base = name.rsplit("/", 1)[1]
            targets = [base]
            if base.startswith("libonnxruntime.so."):
                targets += ["libonnxruntime.so", "libonnxruntime.so.1"]
            for t in targets:
                open(f"{out}/{t}", "wb").write(data)
PY
  rm -rf "$_ort_dir/wheel"
fi
export ORT_LIB_LOCATION="$_ort_dir"
export ORT_PREFER_DYNAMIC_LINK=1
export LD_LIBRARY_PATH="$_ort_dir${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
unset _ort_dir
