//! GDI: only off-screen bookkeeping. Nothing is drawn.
use super::{apis, user32};
use crate::guest::*;

fn caps(n: u32) -> u32 {
    match n { 8 | 118 => user32::SCREEN.0 as u32, 10 | 117 => user32::SCREEN.1 as u32, 12 => 32, 14 => 1, 24 => u32::MAX, 88 | 90 => 96, 116 => 60, _ => 0 }
}
/// Fixed-size cell metrics.
fn extent(a: &[u32]) -> HostResult { write(a[3], [a[2] * 8, 16]); Ok(1) }
fn dib_section(a: &[u32]) -> HostResult {
    let (w, h, bpp) = (read::<i32>(a[1] + 4), read::<i32>(a[1] + 8).unsigned_abs(), read::<u16>(a[1] + 14) as u32);
    let bits = alloc((w as u32 * bpp).div_ceil(32) * 4 * h, true);
    if a[3] != 0 { write(a[3], bits); }
    Ok(user32::fake_handle())
}

apis! { "gdi32.dll";
    "GetDeviceCaps"(2) |_, a| Ok(caps(a[1]));
    "GetStockObject"(1) |_, a| Ok(0x4e_0000 + a[0]);
    "CreateCompatibleDC"(1) |_, _| Ok(user32::fake_handle());
    "CreateCompatibleBitmap"(3) |_, _| Ok(user32::fake_handle());
    "CreateBitmap"(5) |_, _| Ok(user32::fake_handle());
    "CreateDIBitmap"(6) |_, _| Ok(user32::fake_handle());
    "CreateDIBSection"(6) |_, a| dib_section(a);
    "CreateFontA"(14) |_, _| Ok(user32::fake_handle());
    "CreateFontW"(14) |_, _| Ok(user32::fake_handle());
    "CreatePen"(3) |_, _| Ok(user32::fake_handle());
    "CreateSolidBrush"(1) |_, _| Ok(user32::fake_handle());
    "SelectObject"(2) |_, a| Ok(a[1]);
    "DeleteObject"(1) |_, _| Ok(1);
    "DeleteDC"(1) |_, _| Ok(1);
    "GetObjectA"(3) |_, a| { put_bytes(a[2], &vec![0; a[1] as usize]); Ok(a[1]) };
    "SetBkColor"(2) |_, _| Ok(0);
    "SetBkMode"(2) |_, _| Ok(1);
    "SetTextColor"(2) |_, _| Ok(0);
    "BitBlt"(9) |_, _| Ok(1);
    "StretchBlt"(11) |_, _| Ok(1);
    "PatBlt"(6) |_, _| Ok(1);
    "TextOutW"(5) |_, _| Ok(1);
    "ExtTextOutA"(8) |_, _| Ok(1);
    "GetTextExtentPoint32A"(4) |_, a| extent(a);
    "GetTextExtentPoint32W"(4) |_, a| extent(a);
    "SetDeviceGammaRamp"(2) |_, _| Ok(1);
}
