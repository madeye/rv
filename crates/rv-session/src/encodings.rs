use rv_core::QualityPreset;

use crate::rfb::Encoding;

pub fn encodings_for(quality: QualityPreset) -> Vec<Encoding> {
    let mut list = match quality {
        QualityPreset::Best => vec![Encoding::Tight, Encoding::CopyRect],
        QualityPreset::Fast => vec![Encoding::Zrle, Encoding::CopyRect],
        QualityPreset::Auto => vec![
            Encoding::Tight,
            Encoding::Zrle,
            Encoding::Trle,
            Encoding::CopyRect,
        ],
    };
    list.push(Encoding::DesktopSize);
    // No `Cursor`: the compositor has no local cursor layer, so the server
    // must keep drawing the pointer into the framebuffer itself.
    list.push(Encoding::Raw);
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_includes_raw() {
        for q in [
            QualityPreset::Auto,
            QualityPreset::Best,
            QualityPreset::Fast,
        ] {
            let e = encodings_for(q);
            assert!(e.contains(&Encoding::Raw));
            assert!(e.contains(&Encoding::DesktopSize));
            assert!(!e.contains(&Encoding::Cursor));
        }
    }
}
