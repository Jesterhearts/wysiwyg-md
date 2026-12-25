use std::io;
use std::io::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use crossterm::cursor::MoveTo;
use crossterm::queue;

const KITTY_CHUNK_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KittyPlacement {
    pub image_id: u32,
    pub placement_id: u32,
    pub screen_x: u16,
    pub screen_y: u16,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub cols: u16,
    pub rows: u16,
    pub z: i32,
}

pub fn write_delete_placements(out: &mut impl Write) -> io::Result<()> {
    out.write_all(b"\x1b_Ga=d,d=a,q=2\x1b\\")
}

pub fn write_delete_all(out: &mut impl Write) -> io::Result<()> {
    out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")
}

pub fn write_free_image(
    out: &mut impl Write,
    id: u32,
) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

pub fn write_transmit_rgba(
    out: &mut impl Write,
    id: u32,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> io::Result<()> {
    let encoded = BASE64.encode(rgba);
    let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(KITTY_CHUNK_BYTES).collect();
    if chunks.is_empty() {
        return write!(
            out,
            "\x1b_Ga=t,f=32,s={width},v={height},i={id},q=2,m=0;\x1b\\"
        );
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let more = usize::from(index + 1 < chunks.len());
        if index == 0 {
            write!(
                out,
                "\x1b_Ga=t,f=32,s={width},v={height},i={id},q=2,m={more};"
            )?;
        } else {
            write!(out, "\x1b_Gm={more},q=2;")?;
        }
        out.write_all(chunk)?;
        out.write_all(b"\x1b\\")?;
    }
    Ok(())
}

pub fn write_place_image(
    out: &mut impl Write,
    placement: KittyPlacement,
) -> io::Result<()> {
    queue!(out, MoveTo(placement.screen_x, placement.screen_y))?;
    if placement.z != 0 {
        write!(
            out,
            "\x1b_Ga=p,i={},p={},x=0,y={},w={},h={},c={},r={},z={},C=1,q=2\x1b\\",
            placement.image_id,
            placement.placement_id,
            placement.src_y,
            placement.src_w,
            placement.src_h,
            placement.cols,
            placement.rows,
            placement.z,
        )
    } else {
        write!(
            out,
            "\x1b_Ga=p,i={},p={},x=0,y={},w={},h={},c={},r={},C=1,q=2\x1b\\",
            placement.image_id,
            placement.placement_id,
            placement.src_y,
            placement.src_w,
            placement.src_h,
            placement.cols,
            placement.rows,
        )
    }
}
