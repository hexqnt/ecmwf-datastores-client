use std::str::FromStr;

use anyhow::{Context, Result, ensure};
use serde::{
    Deserialize,
    de::value::{Error as ValueError, StrDeserializer},
};

use super::CompressionLevel;

/// Storage type for a packed numeric field.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PackedType {
    /// Signed 16-bit integers.
    #[default]
    #[serde(alias = "int16")]
    I16,
    /// Signed 32-bit integers.
    #[serde(alias = "int32")]
    I32,
}

/// A local packing rule for one named `NetCDF` variable.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Packing {
    /// Exact variable name in the downloaded file.
    pub field: String,
    /// Physical units per integer step.
    pub scale_factor: f64,
    /// Physical value represented by zero.
    #[serde(default)]
    pub add_offset: f64,
    /// Signed storage type.
    #[serde(default)]
    pub data_type: PackedType,
}

impl FromStr for Packing {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let mut fields = s.split(':');
        let (Some(field), Some(scale), Some(offset)) =
            (fields.next(), fields.next(), fields.next())
        else {
            anyhow::bail!("expected FIELD:SCALE:OFFSET[:TYPE]");
        };
        let data_type = match fields.next() {
            None => PackedType::default(),
            Some(value) => PackedType::deserialize(StrDeserializer::<ValueError>::new(value))
                .context("expected packing type i16 or i32")?,
        };
        ensure!(
            fields.next().is_none(),
            "expected FIELD:SCALE:OFFSET[:TYPE]"
        );
        Ok(Self {
            field: field.to_owned(),
            scale_factor: scale.parse().context("invalid scale factor")?,
            add_offset: offset.parse().context("invalid offset")?,
            data_type,
        })
    }
}

/// Validated local transformations applied when writing a `NetCDF` file.
#[derive(Clone, Debug, Default)]
pub struct Encoding {
    pub(crate) compression: CompressionLevel,
    pub(crate) packing: Vec<Packing>,
}

impl Encoding {
    /// Combines independent compression and packing settings.
    pub fn new(compression: CompressionLevel, packing: Vec<Packing>) -> Result<Self> {
        ensure!(
            packing.is_empty() || cfg!(feature = "netcdf-assembly"),
            "packing requires the netcdf-assembly feature"
        );
        for (index, rule) in packing.iter().enumerate() {
            let name = &rule.field;
            ensure!(!name.trim().is_empty(), "packing field must not be empty");
            ensure!(
                !packing[..index].iter().any(|other| other.field == *name),
                "duplicate packing field `{name}`"
            );
            ensure!(
                rule.scale_factor.is_finite() && rule.scale_factor > 0.0,
                "packing scale_factor for `{name}` must be finite and positive"
            );
            ensure!(
                rule.add_offset.is_finite(),
                "packing add_offset for `{name}` must be finite"
            );
        }
        Ok(Self {
            compression,
            packing,
        })
    }

    /// Whether a single download must also be rewritten.
    pub fn enabled(&self) -> bool {
        self.compression.enabled() || !self.packing.is_empty()
    }
}

impl From<CompressionLevel> for Encoding {
    fn from(compression: CompressionLevel) -> Self {
        Self {
            compression,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{config::RetrievalSpec, plan::build_plan};

    #[test]
    fn cli_packing_accepts_the_same_storage_names_as_toml() {
        use super::{PackedType, Packing};
        for (suffix, kind) in [
            ("", PackedType::I16),
            (":i16", PackedType::I16),
            (":int16", PackedType::I16),
            (":i32", PackedType::I32),
            (":int32", PackedType::I32),
        ] {
            let rule = format!("t2m:0.01:273.15{suffix}")
                .parse::<Packing>()
                .unwrap();
            assert_eq!(rule.data_type, kind);
        }
        for invalid in ["t2m:1", "t2m:1:0:f32", "t2m:1:0:i16:extra"] {
            assert!(invalid.parse::<Packing>().is_err());
        }
    }

    #[test]
    fn packing_is_local_and_stages_even_a_single_file() {
        let config = r#"
dataset = "example"
output = "daily.nc"
[[packing]]
field = "t2m"
scale_factor = 0.01
add_offset = 273.15
[request]
data_format = "netcdf"
"#;
        let result = RetrievalSpec::parse(config);
        if !cfg!(feature = "netcdf-assembly") {
            assert!(result.is_err());
            return;
        }
        let spec = result.unwrap();
        let plan = build_plan(&spec).unwrap();
        assert_eq!(
            plan[0].output().to_str(),
            Some(".daily.part-0001-of-0001.nc")
        );
        assert!(!plan[0].selection().as_map().contains_key("packing"));
        for invalid in ["0", "-1", "nan", "inf"] {
            assert!(RetrievalSpec::parse(&config.replace("0.01", invalid)).is_err());
        }
        assert!(RetrievalSpec::parse(&config.replace("273.15", "inf")).is_err());
        assert!(RetrievalSpec::parse(&config.replace("netcdf", "grib")).is_err());
        assert!(
            RetrievalSpec::parse(&format!(
                "{config}\n[[packing]]\nfield='t2m'\nscale_factor=1.0"
            ))
            .is_err()
        );
    }
}
