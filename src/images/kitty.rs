use std::io;
use std::io::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use super::PlacementSizing;
use crate::terminal::write_move_to;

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
    pub sizing: PlacementSizing,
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
    write_move_to(out, placement.screen_x, placement.screen_y)?;
    write!(
        out,
        "\x1b_Ga=p,i={},p={},x=0,y={},w={},h={}",
        placement.image_id,
        placement.placement_id,
        placement.src_y,
        placement.src_w,
        placement.src_h,
    )?;
    if placement.sizing == PlacementSizing::FitCells {
        write!(out, ",c={},r={}", placement.cols, placement.rows)?;
    }
    if placement.z != 0 {
        write!(out, ",z={}", placement.z)?;
    }
    out.write_all(b",C=1,q=2\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::KittyPlacement;
    use super::PlacementSizing;
    use super::write_place_image;
    use super::write_transmit_rgba;

    #[test]
    fn encodes_chunked_kitty_transmission_and_placement() {
        let rgba = vec![255u8; 4000];
        let mut out = Vec::new();
        write_transmit_rgba(&mut out, 7, 10, 100, &rgba).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("\x1b_Ga=t,f=32,s=10,v=100,i=7,q=2,m=1;"));
        assert!(text.contains("\x1b\\\x1b_Gm=0,q=2;"));
        assert!(text.ends_with("\x1b\\"));

        let mut place = Vec::new();
        write_place_image(
            &mut place,
            KittyPlacement {
                image_id: 7,
                placement_id: 2,
                screen_x: 4,
                screen_y: 3,
                src_y: 40,
                src_w: 100,
                src_h: 60,
                cols: 10,
                rows: 3,
                z: 0,
                sizing: PlacementSizing::FitCells,
            },
        )
        .unwrap();
        let place_text = String::from_utf8(place).unwrap();
        assert!(
            place_text.ends_with("\x1b_Ga=p,i=7,p=2,x=0,y=40,w=100,h=60,c=10,r=3,C=1,q=2\x1b\\")
        );

        let mut behind = Vec::new();
        write_place_image(
            &mut behind,
            KittyPlacement {
                image_id: 7,
                placement_id: 3,
                screen_x: 2,
                screen_y: 1,
                src_y: 0,
                src_w: 40,
                src_h: 20,
                cols: 4,
                rows: 1,
                z: -1,
                sizing: PlacementSizing::FitCells,
            },
        )
        .unwrap();
        let behind_text = String::from_utf8(behind).unwrap();
        assert!(
            behind_text.ends_with("\x1b_Ga=p,i=7,p=3,x=0,y=0,w=40,h=20,c=4,r=1,z=-1,C=1,q=2\x1b\\")
        );

        let mut exact = Vec::new();
        write_place_image(
            &mut exact,
            KittyPlacement {
                image_id: 7,
                placement_id: 4,
                screen_x: 4,
                screen_y: 3,
                src_y: 40,
                src_w: 100,
                src_h: 60,
                cols: 10,
                rows: 3,
                z: 0,
                sizing: PlacementSizing::PixelExact,
            },
        )
        .unwrap();
        let exact_text = String::from_utf8(exact).unwrap();
        assert!(exact_text.ends_with("\x1b_Ga=p,i=7,p=4,x=0,y=40,w=100,h=60,C=1,q=2\x1b\\"));

        let mut exact_behind = Vec::new();
        write_place_image(
            &mut exact_behind,
            KittyPlacement {
                image_id: 7,
                placement_id: 5,
                screen_x: 2,
                screen_y: 1,
                src_y: 0,
                src_w: 40,
                src_h: 20,
                cols: 4,
                rows: 1,
                z: -1,
                sizing: PlacementSizing::PixelExact,
            },
        )
        .unwrap();
        let exact_behind_text = String::from_utf8(exact_behind).unwrap();
        assert!(
            exact_behind_text.ends_with("\x1b_Ga=p,i=7,p=5,x=0,y=0,w=40,h=20,z=-1,C=1,q=2\x1b\\")
        );
    }
}
