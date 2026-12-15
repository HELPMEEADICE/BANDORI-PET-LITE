//! Embedded application artwork shared by native windows and the tray.

pub(crate) fn icon_rgba(size: u32, revue: bool) -> Result<image::RgbaImage, image::ImageError> {
    let bytes: &[u8] = if revue {
        include_bytes!("../../../assets/band_logo/revue_starlight.png")
    } else {
        include_bytes!("../../../assets/icons/bandori.png")
    };
    Ok(image::load_from_memory(bytes)?
        .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
        .into_rgba8())
}

#[cfg(test)]
mod tests {
    #[test]
    fn brand_icon_has_visible_pixels_and_a_transparent_background() {
        for (size, revue) in [
            (16, false),
            (32, false),
            (48, false),
            (32, true),
            (48, true),
        ] {
            let image = super::icon_rgba(size, revue).unwrap();
            assert_eq!(image.dimensions(), (size, size));
            assert!(image.pixels().any(|pixel| pixel.0[3] > 200));
            assert!(image.pixels().any(|pixel| pixel.0[3] == 0));
        }
    }
}
