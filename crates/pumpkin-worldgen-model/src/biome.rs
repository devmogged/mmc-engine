use serde::Deserialize;

use crate::noise_settings::ParameterStruct;

/// A direct entry in a Minecraft multi-noise biome source.
#[derive(Deserialize)]
pub struct ClimateEntry {
    pub biome: String,
    parameters: ClimatePoint,
}

#[derive(Deserialize)]
struct ClimatePoint {
    temperature: ParameterStruct,
    humidity: ParameterStruct,
    continentalness: ParameterStruct,
    erosion: ParameterStruct,
    depth: ParameterStruct,
    weirdness: ParameterStruct,
    offset: f32,
}

impl ClimateEntry {
    /// Returns the quantized climate ranges after validating the vanilla codec's bounds.
    pub fn parameter_space(&self) -> Result<[(i64, i64); 7], &'static str> {
        let point = &self.parameters;
        let parameters = [
            &point.temperature,
            &point.humidity,
            &point.continentalness,
            &point.erosion,
            &point.depth,
            &point.weirdness,
        ];
        let mut ranges = [(0, 0); 7];
        for (index, parameter) in parameters.into_iter().enumerate() {
            let (min, max) = parameter.bounds();
            if !(-2.0..=2.0).contains(&min) || !(min..=2.0).contains(&max) {
                return Err("climate range bounds must be ordered and within -2..=2");
            }
            ranges[index] = parameter.quantized();
        }
        if !(0.0..=1.0).contains(&point.offset) {
            return Err("climate offset must be within 0..=1");
        }
        ranges[6] = ParameterStruct::Point(point.offset).quantized();
        Ok(ranges)
    }
}
