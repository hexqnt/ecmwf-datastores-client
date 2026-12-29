use crate::CollectionId;

/// Strategy used to translate structured temporal fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DatasetProfile {
    /// A collection for which only exact raw fields are understood.
    Other,

    /// Daily ERA5 statistics grouped by year.
    Era5Daily,

    /// Hourly disk-backed ERA5 datasets allowing multi-year selections.
    Era5Hourly,

    /// Monthly ERA5 data allowing multi-year selections.
    Era5Monthly,

    /// ERA5 Complete using MARS expressions.
    Era5Complete,

    /// Hourly ERA5-Land data restricted to one month per request.
    Era5LandHourly,
}

// Generate direct string matches to avoid scanning axis lists while estimating each part.
macro_rules! profile_axes {
    ($($($profile:ident)|+ => [$($axis:literal),* $(,)?]),+ $(,)?) => {
        pub(super) const fn cost_split_axes(self) -> &'static [&'static str] {
            match self {
                $($(Self::$profile)|+ => &[$($axis),*],)+
            }
        }

        #[inline]
        pub(super) fn known_axis(self, key: &str) -> Option<&'static str> {
            match self {
                $($(Self::$profile)|+ => match key {
                    $($axis => Some($axis),)*
                    _ => None,
                },)+
            }
        }
    };
}

impl DatasetProfile {
    #[inline]
    pub(super) fn calendar_axis(self, key: &str) -> Option<&'static str> {
        if matches!(self, Self::Era5Complete | Self::Other) {
            None
        } else {
            self.known_axis(key)
        }
    }

    /// Selects the built-in profile for a collection identifier.
    pub fn for_collection(id: &CollectionId) -> Self {
        match id.as_str() {
            "reanalysis-era5-pressure-levels" | "reanalysis-era5-single-levels" => Self::Era5Hourly,
            "reanalysis-era5-land" => Self::Era5LandHourly,
            "derived-era5-single-levels-daily-statistics" => Self::Era5Daily,
            "reanalysis-era5-land-monthly-means"
            | "reanalysis-era5-single-levels-monthly-means"
            | "reanalysis-era5-pressure-levels-monthly-means" => Self::Era5Monthly,
            "reanalysis-era5-complete" => Self::Era5Complete,
            _ => Self::Other,
        }
    }

    profile_axes! {
        Era5Hourly | Era5LandHourly => [
            "year",
            "month",
            "day",
            "time",
            "pressure_level",
            "variable",
            "product_type",
        ],
        Era5Daily => [
            "year",
            "month",
            "day",
            "variable",
            "product_type",
            "daily_statistic",
            "frequency",
        ],
        Era5Monthly => [
            "year",
            "month",
            "time",
            "pressure_level",
            "variable",
            "product_type",
        ],
        Era5Complete => [
            "date", "time", "levelist", "param", "number", "step", "type", "stream",
        ],
        Other => [],
    }
}
