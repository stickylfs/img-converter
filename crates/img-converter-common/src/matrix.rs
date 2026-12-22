use crate::config::IniConfig;
use crate::format::ImageFormat;

/// Centralized conversion matrix defining allowed source -> target format transitions.
pub struct ConversionMatrix;

impl ConversionMatrix {
    /// Formats that `source` can be converted to: every output format except itself.
    pub fn valid_targets(source: ImageFormat) -> impl Iterator<Item = ImageFormat> {
        ImageFormat::OUTPUT_FORMATS
            .iter()
            .copied()
            .filter(move |&target| target != source)
    }

    /// Checks if a single conversion from `source` to `target` is permitted.
    pub fn is_conversion_allowed(source: ImageFormat, target: ImageFormat) -> bool {
        Self::valid_targets(source).any(|t| t == target)
    }

    /// Computes the valid target formats for a collection of input formats.
    pub fn get_targets_for_selection(sources: &[ImageFormat]) -> Vec<ImageFormat> {
        match sources {
            [] => Vec::new(),
            [first, rest @ ..] if rest.iter().all(|f| f == first) => {
                Self::valid_targets(*first).collect()
            }
            _ => ImageFormat::OUTPUT_FORMATS.to_vec(),
        }
    }

    /// Computes valid targets for a selection filtered through the user's config whitelist.
    pub fn get_targets_for_selection_with_config(
        sources: &[ImageFormat],
        config: &IniConfig,
    ) -> Vec<ImageFormat> {
        let mut targets = Self::get_targets_for_selection(sources);
        targets.retain(|&format| config.is_format_enabled(format));
        targets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_targets_exclude_the_source() {
        let all = ImageFormat::OUTPUT_FORMATS;
        let targets =
            |sources: &[ImageFormat]| ConversionMatrix::get_targets_for_selection(sources);
        for &format in all {
            assert!(!targets(&[format, format]).contains(&format));
            assert_eq!(targets(&[format]).len(), all.len() - 1);
        }
        assert_eq!(targets(&[ImageFormat::Svg]), all);
        assert_eq!(targets(&[ImageFormat::Png, ImageFormat::Jpeg]), all);
        assert!(targets(&[]).is_empty());
    }

    #[test]
    fn test_whitelist_filtering() {
        let config = IniConfig {
            enabled_formats: Some(vec![ImageFormat::Png, ImageFormat::Webp]),
            ..Default::default()
        };

        let targets =
            ConversionMatrix::get_targets_for_selection_with_config(&[ImageFormat::Jpeg], &config);
        assert_eq!(targets, vec![ImageFormat::Png, ImageFormat::Webp]);
    }
}
