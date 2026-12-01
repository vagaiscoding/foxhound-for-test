//! A small FPS badge copied onto the swap chain so it remains visible in full screen.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{Host, HostList, transition};

const CELL: (u32, u32) = (6, 9);
const RIM: u32 = 4;
const UPLOADS: usize = 4;

fn enabled() -> &'static AtomicBool {
    static ENABLED: std::sync::OnceLock<AtomicBool> = std::sync::OnceLock::new();
    ENABLED.get_or_init(|| AtomicBool::new(!std::env::var("VICTORY_FPS_LINE").is_ok_and(|v| v.trim() == "0")))
}

fn glyph(c: u8) -> [u8; 7] {
    match c {
        b'0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        b'1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        b'3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        b'4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        b'5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        b'6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        b'7' => [0b11111, 0b00001, 0b00010, 0b00010, 0b00100, 0b00100, 0b00100],
        b'8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        b'9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        b'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        b'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        b'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        b':' => [0, 0b01100, 0b01100, 0, 0b01100, 0b01100, 0],
        b'.' => [0, 0, 0, 0, 0, 0b01100, 0b01100],
        b' ' => [0; 7],
        _ => [0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111],
    }
}

fn dimensions(text: &str, scale: u32) -> (u32, u32) {
    ((text.len() as u32 * CELL.0 + 2 * RIM) * scale, (CELL.1 + 2 * RIM) * scale)
}

fn colours(format: DXGI_FORMAT) -> Option<[&'static [u8]; 2]> {
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM => [&[0, 0, 0, 0xFF], &[0xFF; 4]],
        DXGI_FORMAT_R10G10B10A2_UNORM => [&[0, 0, 0, 0xC0], &[0xFF; 4]],
        DXGI_FORMAT_R16G16B16A16_FLOAT => [
            &[0, 0, 0, 0, 0, 0, 0, 0x3C],
            &[0, 0x3C, 0, 0x3C, 0, 0x3C, 0, 0x3C],
        ],
        _ => return None,
    })
}

fn painted(text: &str, scale: u32, colours: [&[u8]; 2], pitch: usize) -> Vec<u8> {
    let (width, height) = dimensions(text, scale);
    let bytes = colours[0].len();
    let mut out = vec![0; pitch * height as usize];
    for y in 0..height / scale {
        for x in 0..width / scale {
            let glyph_x = x.saturating_sub(RIM) / CELL.0;
            let local_x = x.saturating_sub(RIM) % CELL.0;
            let local_y = y.saturating_sub(RIM) % CELL.1;
            let lit = x >= RIM
                && y >= RIM
                && local_x < 5
                && local_y < 7
                && text.as_bytes().get(glyph_x as usize).is_some_and(|c| {
                    glyph(*c)[local_y as usize] & (1 << (4 - local_x)) != 0
                });
            let pixel = colours[usize::from(lit)];
            let top = pitch * (y * scale) as usize;
            for sy in 0..scale {
                let row = top + sy as usize * pitch;
                for sx in 0..scale {
                    let at = row + (x * scale + sx) as usize * bytes;
                    out[at..at + bytes].copy_from_slice(pixel);
                }
            }
        }
    }
    out
}

struct Buffers {
    format: DXGI_FORMAT,
    scale: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    turn: usize,
    fresh: bool,
    card_source: bool,
}

// SAFETY: resources are free-threaded; mapped memory is written under the presenter's lock.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, scale: u32, text: &str) -> Option<Buffers> {
        let (width, height) = dimensions(text, scale);
        let pitch = (width * colours(format)?[0].len() as u32).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: a plain D3D12 buffer creation.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Buffers { format, scale, pitch, uploads, card: card?, turn: 0, fresh: false, card_source: false })
    }

    fn write(&mut self, text: &str) -> bool {
        let Some(colours) = colours(self.format) else { return false };
        let picture = painted(text, self.scale, colours, self.pitch as usize);
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: the upload buffer was mapped at allocation and is large enough for this picture.
        unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), self.uploads[self.turn].1, picture.len()) };
        self.fresh = true;
        true
    }

    fn copy(&mut self, list: &ID3D12GraphicsCommandList) {
        if !self.fresh {
            return;
        }
        // SAFETY: the upload source and card buffer live through the recorded copy.
        unsafe {
            if self.card_source {
                list.ResourceBarrier(&[transition(&self.card, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            }
            list.CopyResource(&self.card, &self.uploads[self.turn].0);
            list.ResourceBarrier(&[transition(&self.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        }
        self.card_source = true;
        self.fresh = false;
    }
}

pub(super) struct Overlay {
    buffers: Option<Buffers>,
    size: (u32, u32, DXGI_FORMAT),
    last_text: String,
    rendered_text: String,
    last_tenths: Option<u32>,
    failed: bool,
}

impl Overlay {
    pub(super) fn new() -> Overlay {
        Overlay {
            buffers: None,
            size: (0, 0, DXGI_FORMAT_UNKNOWN),
            last_text: String::new(),
            rendered_text: String::new(),
            last_tenths: None,
            failed: false,
        }
    }

    pub(super) fn draw(
        &mut self,
        host: &Host,
        command_list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        fps_tenths: u32,
    ) {
        if !enabled().load(Ordering::Relaxed) {
            return;
        }
        if self.last_tenths != Some(fps_tenths) {
            self.last_text = format!("FPS: {:>3}.{}", (fps_tenths / 10).min(999), fps_tenths % 10);
            self.last_tenths = Some(fps_tenths);
        }
        let scale = (height / 540).max(1);
        if self.size != (width, height, format) {
            // A prior list can still be in flight, so retain its resources until process exit.
            std::mem::forget(self.buffers.take());
            self.size = (width, height, format);
            self.buffers = Buffers::new(host, format, scale, &self.last_text);
            self.failed = self.buffers.is_none();
            self.rendered_text.clear();
        }
        if self.failed {
            return;
        }
        let Some(buffers) = &mut self.buffers else { return };
        if self.rendered_text != self.last_text {
            self.failed = !buffers.write(&self.last_text);
            if !self.failed {
                self.rendered_text.clone_from(&self.last_text);
            }
        }
        if self.failed {
            return;
        }
        let list = &command_list.list;
        // SAFETY: the back buffer is in COPY_DEST and the overlay buffer is in COPY_SOURCE.
        unsafe {
            buffers.copy(list);
            let (w, h) = dimensions(&self.last_text, scale);
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&buffers.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: format,
                            Width: w,
                            Height: h,
                            Depth: 1,
                            RowPitch: buffers.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX { left: 0, top: 0, front: 0, right: w.min(width), bottom: h.min(height), back: 1 };
            let x = width.saturating_sub(w).saturating_sub(12 * scale);
            let y = 12 * scale;
            list.CopyTextureRegion(&to, x, y, 0, &from, Some(&part));
        }
    }
}

