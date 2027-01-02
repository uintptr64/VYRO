#!/bin/sh
# Compiles the painter's HLSL with vkd3d-compiler (vkd3d 1.14 or later), so a
# mistake is found before a Windows machine compiles it at start.
# usage: [VKD3D=vkd3d-compiler] tools/check-shaders.sh
set -eu
cd "$(dirname "$0")/.."
vkd3d=${VKD3D:-vkd3d-compiler}
for stage in vs:vs_4_0 ps:ps_4_0 ps_text:ps_4_0; do
    "$vkd3d" -x hlsl -b dxbc-tpf -e "${stage%:*}" -p "${stage#*:}" -o /dev/null \
        crates/ytm-host/src/shader.hlsl
    echo "ok ${stage%:*} ${stage#*:}"
done
