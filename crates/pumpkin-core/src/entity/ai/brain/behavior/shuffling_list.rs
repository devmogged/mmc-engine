use rand::{Rng, RngExt};

pub struct WeightedEntry<T> {
    pub data: T,
    pub weight: i32,
    rand_weight: f64,
}

impl<T> WeightedEntry<T> {
    #[must_use]
    pub const fn rand_weight(&self) -> f64 {
        self.rand_weight
    }
}

pub struct ShufflingList<T> {
    entries: Vec<WeightedEntry<T>>,
}

impl<T> Default for ShufflingList<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<T> ShufflingList<T> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
        }
    }

    pub fn add(&mut self, data: T, weight: i32) {
        self.entries.push(WeightedEntry {
            data,
            weight,
            rand_weight: 0.0,
        });
    }

    // Java computes `1.0F / weight` in float before widening, so the float division stays.
    pub fn shuffle<R: Rng>(&mut self, rng: &mut R) {
        for entry in &mut self.entries {
            let sample: f32 = rng.random();
            let base = f64::from(sample);
            entry.rand_weight = match entry.weight {
                1 => -base,
                2 => -base.sqrt(),
                w => -base.powf(f64::from(1.0f32 / w as f32)),
            };
        }
        self.entries
            .sort_by(|a, b| a.rand_weight.total_cmp(&b.rand_weight));
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|entry| &entry.data)
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.iter_mut().map(|entry| &mut entry.data)
    }

    #[must_use]
    pub fn entries(&self) -> &[WeightedEntry<T>] {
        &self.entries
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
