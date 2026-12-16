use crate::probe::ProbeResultColorParams;

// from libavfilter/vf_setparams.c
static PRIMARIES: &[&str] = &[
    "bt709",
    "bt470m",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "film",
    "bt2020",
    "smpte428",
    "smpte431",
    "smpte432",
    "jedec-p22",
    "ebu3213",
    "vgamut",
];

static TRANSFERS: &[&str] = &[
    "bt709",
    "bt470m",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "linear",
    "log100",
    "log316",
    "iec61966-2-4",
    "bt1361e",
    "iec61966-2-1",
    "bt2020-10",
    "bt2020-12",
    "smpte2084",
    "smpte428",
    "arib-std-b67",
    "vlog",
];

static MATRICES: &[&str] = &[
    "gbr",
    "bt709",
    "fcc",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "ycgco",
    "ycgco-re",
    "ycgco-ro",
    "bt2020nc",
    "bt2020c",
    "smpte2085",
    "chroma-derived-nc",
    "chroma-derived-c",
    "ictcp",
    "ipt-c2",
];

// libplacebo accepts a subset
static LIBPLACEBO_TRANSFERS: &[&str] = &[
    "bt709",
    "bt470m",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "linear",
    "iec61966-2-4",
    "bt1361e",
    "iec61966-2-1",
    "bt2020-10",
    "bt2020-12",
    "smpte2084",
    "arib-std-b67",
    "vlog",
];

static LIBPLACEBO_MATRICES: &[&str] = &[
    "gbr",
    "bt709",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "ycgco",
    "bt2020nc",
    "bt2020c",
    "ictcp",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ColorTag {
    #[default]
    Unspecified,
    Named(&'static str),
    /// Not unspecified: a bad hint for an HDR transfer must not become SDR tags.
    Unrecognized,
}

impl ColorTag {
    fn parse(value: Option<&str>, accepted: &[&'static str]) -> Self {
        match value.map(str::trim) {
            None | Some("" | "unknown" | "unspecified" | "reserved") => Self::Unspecified,
            Some(value) => accepted
                .iter()
                .find(|name| **name == value)
                .map_or(Self::Unrecognized, |name| Self::Named(name)),
        }
    }

    fn setparams_value(self) -> Option<&'static str> {
        match self {
            Self::Unspecified => Some("unknown"),
            Self::Named(name) => Some(name),
            Self::Unrecognized => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameColor {
    primaries: ColorTag,
    transfer: ColorTag,
    matrix: ColorTag,
    full_range: bool,
}

impl FrameColor {
    pub(crate) const fn bt709() -> Self {
        Self {
            primaries: ColorTag::Named("bt709"),
            transfer: ColorTag::Named("bt709"),
            matrix: ColorTag::Named("bt709"),
            full_range: false,
        }
    }

    pub(crate) const fn hdr10() -> Self {
        Self {
            primaries: ColorTag::Named("bt2020"),
            transfer: ColorTag::Named("smpte2084"),
            matrix: ColorTag::Named("bt2020nc"),
            full_range: false,
        }
    }

    pub(crate) const fn hlg() -> Self {
        Self {
            primaries: ColorTag::Named("bt2020"),
            transfer: ColorTag::Named("arib-std-b67"),
            matrix: ColorTag::Named("bt2020nc"),
            full_range: false,
        }
    }

    pub(crate) const fn is_full_range(&self) -> bool {
        self.full_range
    }

    pub(crate) fn set_full_range(&mut self, full_range: bool) {
        self.full_range = full_range;
    }

    /// Sets all three values: the converter's defaults wash out 10-bit output.
    /// FFmpeg 9 renamed `primaries`/`trc` to `out_primaries`/`out_trc` with no aliases.
    pub(crate) fn to_vpp_amf(self, fallback: Self, out_options: bool) -> String {
        let pick = |tag: ColorTag, fallback: ColorTag, map: fn(&str) -> Option<&'static str>| {
            let name = |tag: ColorTag| match tag {
                ColorTag::Named(name) => map(name),
                _ => None,
            };
            name(tag).or_else(|| name(fallback)).unwrap_or("bt709")
        };
        let prefix = if out_options { "out_" } else { "" };
        format!(
            "color_profile={}:{prefix}primaries={}:{prefix}trc={}",
            pick(self.matrix, fallback.matrix, vpp_amf_profile),
            pick(self.primaries, fallback.primaries, vpp_amf_primaries),
            pick(self.transfer, fallback.transfer, vpp_amf_trc)
        )
    }

    /// No fallback: an untagged source must not get a conversion. No `color_profile`: it
    /// forces studio range unless `out_color_range` is set.
    pub(crate) fn to_vpp_amf_out_tags(self) -> Option<String> {
        let named = |tag: ColorTag, map: fn(&str) -> Option<&'static str>| match tag {
            ColorTag::Named(name) => map(name),
            _ => None,
        };
        let options: Vec<String> = [
            named(self.primaries, vpp_amf_primaries).map(|p| format!("out_primaries={p}")),
            named(self.transfer, vpp_amf_trc).map(|t| format!("out_trc={t}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!options.is_empty()).then(|| options.join(":"))
    }

    pub(crate) fn is_bt2020(&self) -> bool {
        matches!(self.matrix, ColorTag::Named("bt2020nc" | "bt2020c"))
    }

    /// `None` for an unrecognized name: setparams would fail the filter graph.
    pub(crate) fn to_setparams(self) -> Option<String> {
        Some(format!(
            "setparams=color_primaries={}:color_trc={}:colorspace={}",
            self.primaries.setparams_value()?,
            self.transfer.setparams_value()?,
            self.matrix.setparams_value()?
        ))
    }

    /// Output tags that stop libplacebo converting colors. colorspace is always set: with
    /// several inputs it can follow the overlay (RGB). Unset primaries and transfer follow
    /// the first input.
    pub(crate) fn to_libplacebo(self) -> String {
        let named = |tag: ColorTag, accepted: &[&str]| match tag {
            ColorTag::Named(name) if accepted.contains(&name) => Some(name),
            _ => None,
        };
        let mut options = vec![format!(
            "colorspace={}",
            named(self.matrix, LIBPLACEBO_MATRICES).unwrap_or("unknown")
        )];
        if let Some(primaries) = named(self.primaries, PRIMARIES) {
            options.push(format!("color_primaries={primaries}"));
        }
        if let Some(transfer) = named(self.transfer, LIBPLACEBO_TRANSFERS) {
            options.push(format!("color_trc={transfer}"));
        }
        options.join(":")
    }

    pub(crate) fn as_bt709_around(self, filter: &str) -> Option<String> {
        let restore = self.to_setparams()?;
        let bt709 = Self::bt709().to_setparams()?;
        Some(format!("{bt709},{filter},{restore}"))
    }
}

fn vpp_amf_profile(matrix: &str) -> Option<&'static str> {
    match matrix {
        "bt709" => Some("bt709"),
        "bt470bg" | "smpte170m" => Some("bt601"),
        "bt2020nc" | "bt2020c" => Some("bt2020"),
        _ => None,
    }
}

fn vpp_amf_primaries(primaries: &str) -> Option<&'static str> {
    PRIMARIES
        .iter()
        .copied()
        .find(|name| *name == primaries && !matches!(primaries, "ebu3213" | "vgamut"))
}

// vpp_amf names some transfers differently than setparams
fn vpp_amf_trc(transfer: &str) -> Option<&'static str> {
    match transfer {
        "bt470m" => Some("gamma22"),
        "bt470bg" => Some("gamma28"),
        "log100" => Some("log"),
        "log316" => Some("log-sqrt"),
        "bt1361e" => Some("bt1361-ecg"),
        "vlog" => None,
        _ => TRANSFERS.iter().copied().find(|name| *name == transfer),
    }
}

impl From<&ProbeResultColorParams> for FrameColor {
    fn from(params: &ProbeResultColorParams) -> Self {
        Self {
            primaries: ColorTag::parse(params.color_primaries.as_deref(), PRIMARIES),
            transfer: ColorTag::parse(params.color_transfer.as_deref(), TRANSFERS),
            matrix: ColorTag::parse(params.color_space.as_deref(), MATRICES),
            full_range: params.color_range.as_deref().map(str::trim) == Some("pc"),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn frame_color(
        primaries: Option<&str>,
        transfer: Option<&str>,
        space: Option<&str>,
    ) -> FrameColor {
        FrameColor::from(&ProbeResultColorParams {
            color_primaries: primaries.map(String::from),
            color_transfer: transfer.map(String::from),
            color_space: space.map(String::from),
            ..Default::default()
        })
    }

    #[rstest]
    #[case::hdr10(
        Some("bt2020"),
        Some("smpte2084"),
        Some("bt2020nc"),
        Some("setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc")
    )]
    #[case::missing_and_empty(
        None,
        Some(""),
        Some("bt2020nc"),
        Some("setparams=color_primaries=unknown:color_trc=unknown:colorspace=bt2020nc")
    )]
    #[case::reserved(
        Some("reserved"),
        Some("bt2020-10"),
        Some("bt2020c"),
        Some("setparams=color_primaries=unknown:color_trc=bt2020-10:colorspace=bt2020c")
    )]
    #[case::unrecognized(Some("bt2020"), Some("pq"), Some("bt2020nc"), None)]
    fn to_setparams(
        #[case] primaries: Option<&str>,
        #[case] transfer: Option<&str>,
        #[case] space: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            frame_color(primaries, transfer, space)
                .to_setparams()
                .as_deref(),
            expected
        );
    }

    #[rstest]
    #[case::ncl(Some("bt2020nc"), true)]
    #[case::cl(Some("bt2020c"), true)]
    #[case::bt709(Some("bt709"), false)]
    #[case::unspecified(None, false)]
    fn is_bt2020(#[case] space: Option<&str>, #[case] expected: bool) {
        assert_eq!(frame_color(None, None, space).is_bt2020(), expected);
    }

    #[rstest]
    #[case::hdr10(
        frame_color(Some("bt2020"), Some("smpte2084"), Some("bt2020nc")),
        FrameColor::bt709(),
        "color_profile=bt2020:primaries=bt2020:trc=smpte2084"
    )]
    #[case::bt601(
        frame_color(Some("smpte170m"), Some("bt470bg"), Some("smpte170m")),
        FrameColor::bt709(),
        "color_profile=bt601:primaries=smpte170m:trc=gamma28"
    )]
    #[case::untagged_sdr(
        frame_color(None, None, None),
        FrameColor::bt709(),
        "color_profile=bt709:primaries=bt709:trc=bt709"
    )]
    #[case::untagged_hdr(
        frame_color(None, Some("pq"), None),
        FrameColor::hdr10(),
        "color_profile=bt2020:primaries=bt2020:trc=smpte2084"
    )]
    #[case::not_in_vpp_amf(
        frame_color(Some("ebu3213"), Some("vlog"), Some("ycgco")),
        FrameColor::bt709(),
        "color_profile=bt709:primaries=bt709:trc=bt709"
    )]
    fn to_vpp_amf(#[case] color: FrameColor, #[case] fallback: FrameColor, #[case] expected: &str) {
        assert_eq!(color.to_vpp_amf(fallback, false), expected);
        let renamed = expected
            .replace(":primaries=", ":out_primaries=")
            .replace(":trc=", ":out_trc=");
        assert_eq!(color.to_vpp_amf(fallback, true), renamed);
    }

    #[rstest]
    #[case::bt2020_sdr(
        frame_color(Some("bt2020"), Some("bt2020-10"), Some("bt2020nc")),
        Some("out_primaries=bt2020:out_trc=bt2020-10")
    )]
    #[case::bt601_renamed_trc(
        frame_color(Some("smpte170m"), Some("bt470bg"), Some("smpte170m")),
        Some("out_primaries=smpte170m:out_trc=gamma28")
    )]
    #[case::transfer_only(frame_color(None, Some("bt709"), None), Some("out_trc=bt709"))]
    #[case::untagged(frame_color(None, None, Some("bt709")), None)]
    #[case::not_in_vpp_amf(frame_color(Some("ebu3213"), Some("vlog"), None), None)]
    fn to_vpp_amf_out_tags(#[case] color: FrameColor, #[case] expected: Option<&str>) {
        assert_eq!(color.to_vpp_amf_out_tags().as_deref(), expected);
    }

    #[test]
    fn as_bt709_around_restores_source_tags() {
        assert_eq!(
            FrameColor::hdr10().as_bt709_around("pad_vaapi").as_deref(),
            Some(
                "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,pad_vaapi,\
                 setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc"
            )
        );
    }

    #[test]
    fn libplacebo_tags_keep_only_names_it_accepts() {
        assert_eq!(
            FrameColor::bt709().to_libplacebo(),
            "colorspace=bt709:color_primaries=bt709:color_trc=bt709"
        );
        assert_eq!(FrameColor::default().to_libplacebo(), "colorspace=unknown");
        let params = ProbeResultColorParams {
            color_space: Some(String::from("fcc")),
            color_transfer: Some(String::from("log100")),
            color_primaries: Some(String::from("film")),
            ..Default::default()
        };
        assert_eq!(
            FrameColor::from(&params).to_libplacebo(),
            "colorspace=unknown:color_primaries=film"
        );
    }
}
