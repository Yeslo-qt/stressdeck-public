//! Memory load generator: keeps incompressible data in every page and touches
//! the pages periodically until stopped.
//!
//! Safety rule: at least `max(1 GiB, 10% of total RAM)` must remain free, so
//! requests above `available - required_free` are rejected before allocation.

use std::collections::TryReserveError;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::{LoadError, LoadGenerator, LoadStats, MemoryStats};

/// Page size used for touching and incompressible data (4 KiB on x86_64).
pub const PAGE_SIZE: usize = 4096;
const BLOCK_SIZE: usize = 16 * 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
const ACCESS_INTERVAL: Duration = Duration::from_millis(100);
const ACCESS_SLEEP_STEP: Duration = Duration::from_millis(10);

const RANDOM_INCREMENT: u64 = 0x9E37_79B9_7F4A_7C15;
const RANDOM_MULTIPLIER_1: u64 = 0xBF58_476D_1CE4_E5B9;
const RANDOM_MULTIPLIER_2: u64 = 0x94D0_49BB_1331_11EB;

/// Minimum amount of RAM that must stay free: `max(1 GiB, 10% of total RAM)`.
/// The percentage is rounded up so the remaining free memory is never below
/// the exact 10% threshold.
pub fn required_free_bytes(total_memory_bytes: u64) -> u64 {
    total_memory_bytes.div_ceil(10).max(GIB)
}

/// Memory snapshot and the resulting allocation limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudget {
    pub available_bytes: u64,
    pub required_free_bytes: u64,
    pub max_request_bytes: u64,
}

impl MemoryBudget {
    pub fn from_snapshot(total_memory_bytes: u64, available_memory_bytes: u64) -> Self {
        let required_free_bytes = required_free_bytes(total_memory_bytes);
        let max_request_bytes = available_memory_bytes.saturating_sub(required_free_bytes);
        Self {
            available_bytes: available_memory_bytes,
            required_free_bytes,
            max_request_bytes,
        }
    }

    pub fn validate(&self, requested_bytes: u64) -> Result<(), LoadError> {
        if requested_bytes <= self.max_request_bytes {
            return Ok(());
        }
        Err(LoadError::InsufficientMemory {
            requested_mib: requested_bytes.div_ceil(MIB),
            available_mib: self.available_bytes.div_ceil(MIB),
            required_free_mib: self.required_free_bytes.div_ceil(MIB),
            max_request_mib: self.max_request_bytes.div_ceil(MIB),
        })
    }
}

pub struct MemoryLoad {
    target_bytes: u64,
    budget: MemoryBudget,
    run: Option<MemoryRun>,
}

struct MemoryRun {
    stop: Arc<AtomicBool>,
    touches: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl MemoryLoad {
    pub fn new(target_bytes: u64, budget: MemoryBudget) -> Self {
        Self {
            target_bytes,
            budget,
            run: None,
        }
    }
}

impl LoadGenerator for MemoryLoad {
    fn start(&mut self) -> Result<(), LoadError> {
        if self.run.is_some() {
            return Err(LoadError::AlreadyRunning);
        }
        if self.target_bytes == 0 {
            return Err(LoadError::InvalidParameters(
                "RAM: объём должен быть больше 0".to_string(),
            ));
        }
        self.budget.validate(self.target_bytes)?;

        let blocks = allocate_blocks(self.target_bytes)?;
        let stop = Arc::new(AtomicBool::new(false));
        let touches = Arc::new(AtomicU64::new(0));
        let worker_stop = Arc::clone(&stop);
        let worker_touches = Arc::clone(&touches);

        let handle = thread::Builder::new()
            .name("stressdeck-ram".to_string())
            .spawn(move || access_loop(blocks, &worker_stop, &worker_touches))?;

        self.run = Some(MemoryRun {
            stop,
            touches,
            handle: Some(handle),
        });
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(mut run) = self.run.take() {
            run.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = run.handle.take() {
                // The worker owns the blocks and drops them before exiting, so
                // once join returns the memory has been released.
                let _ = handle.join();
            }
        }
    }

    fn stats(&self) -> LoadStats {
        let running = self.run.is_some();
        let touches = self
            .run
            .as_ref()
            .map_or(0, |run| run.touches.load(Ordering::Relaxed));
        LoadStats::Memory(MemoryStats {
            running,
            allocated_bytes: if running { self.target_bytes } else { 0 },
            target_bytes: self.target_bytes,
            touches,
        })
    }
}

impl Drop for MemoryLoad {
    fn drop(&mut self) {
        <Self as LoadGenerator>::stop(self);
    }
}

fn allocate_blocks(target_bytes: u64) -> Result<Vec<Vec<u8>>, TryReserveError> {
    let block_size = BLOCK_SIZE as u64;
    let block_count = target_bytes.div_ceil(block_size) as usize;
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    blocks.try_reserve_exact(block_count)?;

    let mut remaining = target_bytes;
    let mut block_index = 0_u64;
    while remaining > 0 {
        let len = remaining.min(block_size) as usize;
        let mut block: Vec<u8> = Vec::new();
        block.try_reserve_exact(len)?;
        block.resize(len, 0);
        fill_block(&mut block, block_index);
        blocks.push(block);
        remaining -= len as u64;
        block_index += 1;
    }
    Ok(blocks)
}

fn fill_block(block: &mut [u8], block_index: u64) {
    for (page_index, page) in block.chunks_mut(PAGE_SIZE).enumerate() {
        let seed = block_index.wrapping_mul(RANDOM_INCREMENT)
            ^ (page_index as u64).wrapping_mul(RANDOM_MULTIPLIER_1);
        fill_page(page, seed);
    }
}

fn fill_page(page: &mut [u8], seed: u64) {
    let mut state = seed;
    let (chunks, remainder) = page.as_chunks_mut::<8>();
    for chunk in chunks {
        let value = next_random(&mut state);
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    if !remainder.is_empty() {
        let value = next_random(&mut state);
        let bytes = value.to_le_bytes();
        remainder.copy_from_slice(&bytes[..remainder.len()]);
    }
}

fn next_random(state: &mut u64) -> u64 {
    *state = (*state).wrapping_add(RANDOM_INCREMENT);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(RANDOM_MULTIPLIER_1);
    value = (value ^ (value >> 27)).wrapping_mul(RANDOM_MULTIPLIER_2);
    value ^ (value >> 31)
}

fn access_loop(mut blocks: Vec<Vec<u8>>, stop: &AtomicBool, touches: &AtomicU64) {
    let mut salt = 0_u64;
    while !stop.load(Ordering::Relaxed) {
        for block in &mut blocks {
            for page in block.chunks_mut(PAGE_SIZE) {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let value = touch_page(page, salt);
                std::hint::black_box(value);
                touches.fetch_add(1, Ordering::Relaxed);
                salt = salt.wrapping_add(1);
            }
        }
        sleep_until_next_pass(stop);
    }
}

fn sleep_until_next_pass(stop: &AtomicBool) {
    let mut slept = Duration::ZERO;
    while slept < ACCESS_INTERVAL && !stop.load(Ordering::Relaxed) {
        let step = ACCESS_SLEEP_STEP.min(ACCESS_INTERVAL - slept);
        thread::sleep(step);
        slept += step;
    }
}

fn touch_page(page: &mut [u8], salt: u64) -> u64 {
    let first = page.first().copied().unwrap_or(0);
    let last = page.last().copied().unwrap_or(0);
    if let Some(slot) = page.first_mut() {
        *slot = slot.wrapping_add(1);
    }
    salt.rotate_left(13) ^ u64::from(first) ^ (u64::from(last) << 8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn budget_gib(total_gib: u64, available_gib: u64) -> MemoryBudget {
        MemoryBudget::from_snapshot(total_gib * GIB, available_gib * GIB)
    }

    fn assert_memory_stats(stats: LoadStats, expected_running: bool, expected_allocated: u64) {
        match stats {
            LoadStats::Memory(stats) => {
                assert_eq!(stats.running, expected_running);
                assert_eq!(stats.allocated_bytes, expected_allocated);
            }
            LoadStats::Cpu(_) => panic!("ожидалась статистика RAM"),
            LoadStats::Http(_) => panic!("ожидалась статистика RAM"),
        }
    }

    #[test]
    fn required_free_is_max_of_one_gib_and_ten_percent() {
        assert_eq!(required_free_bytes(512 * MIB), GIB);
        assert_eq!(required_free_bytes(8 * GIB), GIB);
        assert_eq!(required_free_bytes(10 * GIB), GIB);
        assert_eq!(required_free_bytes(15), GIB);
        assert_eq!(required_free_bytes(10 * GIB + 1), GIB + 1);
        assert_eq!(required_free_bytes(16 * GIB), (16 * GIB).div_ceil(10));
    }

    #[test]
    fn budget_rejects_requests_above_reserve() {
        let budget = budget_gib(16, 8);
        let required = (16 * GIB).div_ceil(10);
        assert_eq!(budget.required_free_bytes, required);
        assert_eq!(budget.max_request_bytes, 8 * GIB - required);
        assert!(budget.validate(budget.max_request_bytes).is_ok());
        assert!(matches!(
            budget.validate(budget.max_request_bytes + 1),
            Err(LoadError::InsufficientMemory { .. })
        ));

        let low_memory = budget_gib(4, 1);
        assert_eq!(low_memory.required_free_bytes, GIB);
        assert_eq!(low_memory.max_request_bytes, 0);
        assert!(matches!(
            low_memory.validate(1),
            Err(LoadError::InsufficientMemory { .. })
        ));
    }

    #[test]
    fn memory_load_rejects_request_above_reserve() {
        let budget = budget_gib(4, 2);
        let target = GIB + 1;
        let mut load = MemoryLoad::new(target, budget);
        assert!(matches!(
            load.start(),
            Err(LoadError::InsufficientMemory { .. })
        ));
        assert_memory_stats(load.stats(), false, 0);
        match load.stats() {
            LoadStats::Memory(stats) => assert_eq!(stats.target_bytes, target),
            LoadStats::Cpu(_) => panic!("ожидалась статистика RAM"),
            LoadStats::Http(_) => panic!("ожидалась статистика RAM"),
        }
    }

    #[test]
    fn memory_load_allocates_touches_and_stops() {
        let target = (PAGE_SIZE * 8) as u64;
        let mut load = MemoryLoad::new(target, budget_gib(16, 8));
        assert!(load.start().is_ok());
        assert_memory_stats(load.stats(), true, target);

        thread::sleep(Duration::from_millis(30));
        match load.stats() {
            LoadStats::Memory(stats) => assert!(stats.touches > 0),
            LoadStats::Cpu(_) => panic!("ожидалась статистика RAM"),
            LoadStats::Http(_) => panic!("ожидалась статистика RAM"),
        }

        load.stop();
        assert_memory_stats(load.stats(), false, 0);
    }

    #[test]
    fn memory_load_256_mib_stops_within_one_second() {
        let target = 256 * MIB;
        let mut load = MemoryLoad::new(target, budget_gib(16, 8));
        assert!(load.start().is_ok());
        assert_memory_stats(load.stats(), true, target);

        let started = Instant::now();
        load.stop();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "остановка заняла {elapsed:?}"
        );
        assert_memory_stats(load.stats(), false, 0);
    }

    #[test]
    fn fill_page_writes_varied_non_zero_data() {
        let mut page = vec![0_u8; PAGE_SIZE];
        fill_page(&mut page, 42);
        assert!(page.iter().any(|&byte| byte != 0));
        assert_ne!(&page[..PAGE_SIZE / 4], &page[PAGE_SIZE / 4..PAGE_SIZE / 2]);

        let mut other = vec![0_u8; PAGE_SIZE];
        fill_page(&mut other, 43);
        assert_ne!(page, other);
    }
}
