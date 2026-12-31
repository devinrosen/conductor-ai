//! `conductor-base`'s [`config`](conductor_base::config). The test here is the one that needs the
//! queue's pools; the others are beside the code.

pub use conductor_base::config::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn load_text(text: &str) -> crate::error::Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        load_config_from(&path)
    }

    #[test]
    fn the_compute_pool_has_two_places_unless_queue_pools_sizes_it() {
        use crate::queue::runkon::item::{pool_specs, COMPUTE_POOL};
        let compute = |config: &QueueConfig| -> Vec<u32> {
            pool_specs(config)
                .iter()
                .filter(|spec| spec.key.as_str() == COMPUTE_POOL)
                .filter_map(|spec| spec.size.places())
                .collect()
        };
        assert_eq!(compute(&QueueConfig::default()), [2]);
        let sized = load_text("[queue.pools]\ncompute = 4\n").unwrap();
        assert_eq!(compute(&sized.queue), [4]);
        let zero = load_text("[queue.pools]\ncompute = 0\n").unwrap();
        assert_eq!(compute(&zero.queue), [1]);
        let other = load_text("[queue.pools]\nsimulator = 3\n").unwrap();
        assert_eq!(compute(&other.queue), [2]);
    }
}
