#!/bin/bash
# Fetches and builds DXVK's native Direct3D 9 library into build/dxvk/lib.
set -e
cd "$(dirname "$0")"
V=v3.2.1
[ -d third_party/dxvk ] || git clone -q --depth 1 --branch $V --recurse-submodules --shallow-submodules https://github.com/doitsujin/dxvk third_party/dxvk
meson setup build/dxvk-build third_party/dxvk --buildtype release --prefix "$PWD/build/dxvk" --libdir lib \
    -Denable_d3d8=false -Denable_d3d10=false -Denable_d3d11=false -Denable_dxgi=false -Dnative_sdl2=disabled -Dnative_glfw=disabled -Dnative_sdl3=enabled
nice ninja -C build/dxvk-build install
