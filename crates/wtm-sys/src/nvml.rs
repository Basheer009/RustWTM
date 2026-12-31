//! The load of NVIDIA cards that only compute, such as an A2 in the MCDM
//! driver mode. Windows lists the engines of such a card but counts them all
//! as idle, so its load is asked of NVIDIA's driver instead.
//!
//! The driver is asked on a thread of its own, which only stays while there
//! is such a card: a driver that hangs must not hold up the sample loop, and
//! other PCs never load its library.

use std::ffi::{CString, c_char, c_void};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{s, w};

use crate::gpu::GpuSample;
use crate::gpu_perf::PciAddress;

/// Longest a sample waits for the driver; it answers within a few ms.
const WAIT: Duration = Duration::from_millis(50);
/// A reading older than this is not shown any more.
const FRESH: Duration = Duration::from_secs(10);

/// Loads in percent by the GPU's LUID.
type Loads = Vec<(String, f32)>;

struct Worker {
    asks: SyncSender<()>,
    loads: Receiver<Loads>,
}

/// Adds the load of compute-only cards to GPU samples.
#[derive(Default)]
pub(crate) struct ComputeLoad {
    /// GPUs already looked at.
    seen: Vec<String>,
    worker: Option<Worker>,
    last: Option<(Instant, Loads)>,
    /// The driver answered the last question in time, so it is waited for.
    prompt: bool,
}

impl ComputeLoad {
    pub(crate) fn add(&mut self, sample: &mut GpuSample) {
        self.add_with(sample, || {
            let cards = crate::gpu::nvidia_compute_cards();
            if cards.is_empty() {
                return None;
            }
            let mut driver = Driver::open()?;
            Some(move || driver.loads(&cards))
        });
    }

    /// [`Self::add`] with `open`, run on the new thread, giving what reads
    /// the loads; `None` when there is nothing to read.
    fn add_with<R: FnMut() -> Loads>(
        &mut self,
        sample: &mut GpuSample,
        open: impl FnOnce() -> Option<R> + Send + 'static,
    ) {
        let known = self.seen.len();
        for adapter in &sample.adapters {
            if !self.seen.contains(&adapter.luid) {
                self.seen.push(adapter.luid.clone());
            }
        }
        if self.seen.len() > known {
            (self.last, self.prompt) = (None, false);
            self.worker = start(open);
        }
        self.read();
        if let Some((at, loads)) = &self.last
            && at.elapsed() < FRESH
        {
            merge(sample, loads);
        }
    }

    fn read(&mut self) {
        let Some(worker) = &self.worker else {
            return;
        };
        // An answer that came too late for the sample before.
        let mut ended = false;
        loop {
            match worker.loads.try_recv() {
                Ok(loads) => (self.last, self.prompt) = (Some((Instant::now(), loads)), true),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    ended = true;
                    break;
                }
            }
        }
        // While one question is open there is no room for another.
        if !ended && worker.asks.try_send(()).is_ok() && self.prompt {
            match worker.loads.recv_timeout(WAIT) {
                Ok(loads) => self.last = Some((Instant::now(), loads)),
                Err(RecvTimeoutError::Timeout) => self.prompt = false,
                Err(RecvTimeoutError::Disconnected) => ended = true,
            }
        }
        if ended {
            self.worker = None;
        }
    }
}

fn start<R: FnMut() -> Loads>(open: impl FnOnce() -> Option<R> + Send + 'static) -> Option<Worker> {
    let (asks, questions) = sync_channel(1);
    let (answers, loads) = sync_channel(1);
    std::thread::Builder::new()
        .name("gpu-load".into())
        .spawn(move || {
            let Some(mut read) = open() else {
                return;
            };
            for () in questions {
                if answers.send(read()).is_err() {
                    break;
                }
            }
        })
        .ok()?;
    Some(Worker { asks, loads })
}

/// Shows the driver's load where Windows counted less.
fn merge(sample: &mut GpuSample, loads: &Loads) {
    for (luid, load) in loads {
        if let Some(adapter) = sample.adapters.iter_mut().find(|a| a.luid == *luid) {
            adapter.percent = adapter.percent.max(*load);
            sample.total_percent = sample.total_percent.max(*load);
        }
    }
}

type Device = *mut c_void;

/// `nvmlUtilization_t`: percent of the last sample period.
#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: u32,
    memory: u32,
}

/// NVIDIA's management library, which comes with the driver.
struct Driver {
    by_address: unsafe extern "C" fn(*const c_char, *mut Device) -> i32,
    utilization: unsafe extern "C" fn(Device, *mut Utilization) -> i32,
    shutdown: unsafe extern "C" fn() -> i32,
}

impl Driver {
    fn open() -> Option<Self> {
        type Plain = unsafe extern "system" fn() -> isize;
        // SAFETY: the driver's DLL, searched only in System32 and never freed,
        // so its functions stay valid. The signatures are those of nvml.h.
        unsafe {
            let dll = LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let init = GetProcAddress(dll, s!("nvmlInit_v2"))?;
            let init = std::mem::transmute::<Plain, unsafe extern "C" fn() -> i32>(init);
            let driver = Self {
                by_address: std::mem::transmute::<
                    Plain,
                    unsafe extern "C" fn(*const c_char, *mut Device) -> i32,
                >(GetProcAddress(
                    dll,
                    s!("nvmlDeviceGetHandleByPciBusId_v2"),
                )?),
                utilization: std::mem::transmute::<
                    Plain,
                    unsafe extern "C" fn(Device, *mut Utilization) -> i32,
                >(GetProcAddress(
                    dll,
                    s!("nvmlDeviceGetUtilizationRates"),
                )?),
                shutdown: std::mem::transmute::<Plain, unsafe extern "C" fn() -> i32>(
                    GetProcAddress(dll, s!("nvmlShutdown"))?,
                ),
            };
            if init() != 0 {
                // Not started, so there is nothing to shut down.
                std::mem::forget(driver);
                return None;
            }
            Some(driver)
        }
    }

    fn loads(&mut self, cards: &[(String, PciAddress)]) -> Loads {
        cards
            .iter()
            .filter_map(|(luid, address)| Some((luid.clone(), self.load(*address)?)))
            .collect()
    }

    fn load(&self, address: PciAddress) -> Option<f32> {
        let id = CString::new(bus_id(address)).ok()?;
        let mut device = std::ptr::null_mut();
        let mut load = Utilization::default();
        // SAFETY: the library is started; `id` ends in NUL, and `device` and
        // `load` are writable and of the types nvml.h asks for.
        let read = unsafe {
            (self.by_address)(id.as_ptr(), &mut device) == 0
                && (self.utilization)(device, &mut load) == 0
        };
        read.then(|| load.gpu.min(100) as f32)
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        // SAFETY: ends what `open` started, once.
        unsafe { (self.shutdown)() };
    }
}

/// As `nvidia-smi` writes it: `00000000:01:00.0`.
fn bus_id(address: PciAddress) -> String {
    format!(
        "00000000:{:02X}:{:02X}.{:X}",
        address.bus, address.device, address.function
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::GpuAdapterUsage;

    fn sample() -> GpuSample {
        GpuSample {
            total_percent: 10.0,
            adapters: [("a", 10.0), ("b", 0.0)]
                .map(|(luid, percent)| GpuAdapterUsage {
                    luid: luid.into(),
                    percent,
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        }
    }

    /// Samples until `done`, for at most five seconds.
    fn until<R: FnMut() -> Loads + 'static>(
        load: &mut ComputeLoad,
        open: fn() -> Option<R>,
        done: impl Fn(&ComputeLoad, &GpuSample) -> bool,
    ) {
        let start = Instant::now();
        loop {
            let mut s = sample();
            load.add_with(&mut s, open);
            if done(load, &s) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "never done");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_drivers_load_shows_where_windows_counts_none() {
        let mut load = ComputeLoad::default();
        let open = || Some(|| vec![("b".to_owned(), 70.0), ("gone".to_owned(), 99.0)]);
        until(&mut load, open, |_, s| s.adapters[1].percent == 70.0);
        let mut s = sample();
        load.add_with(&mut s, open);
        assert_eq!(s.total_percent, 70.0);
        assert_eq!(s.adapters[0].percent, 10.0);
        // Windows' own higher count stays.
        merge(&mut s, &vec![("b".to_owned(), 5.0)]);
        assert_eq!(s.adapters[1].percent, 70.0);
    }

    #[test]
    fn without_such_a_card_nothing_stays_running() {
        let mut load = ComputeLoad::default();
        until(
            &mut load,
            || None::<fn() -> Loads>,
            |l, s| {
                assert_eq!(s.total_percent, 10.0);
                l.worker.is_none()
            },
        );
        // Known GPUs are not looked at again.
        load.add_with(&mut sample(), || -> Option<fn() -> Loads> {
            panic!("looked again")
        });
        assert!(load.worker.is_none());
    }

    #[test]
    fn a_hanging_driver_holds_up_one_sample_at_most() {
        let mut load = ComputeLoad::default();
        let open = || {
            let mut asked = 0;
            Some(move || {
                asked += 1;
                if asked > 1 {
                    std::thread::sleep(Duration::from_secs(2));
                }
                vec![("b".to_owned(), 50.0)]
            })
        };
        until(&mut load, open, |_, s| s.adapters[1].percent == 50.0);
        load.add_with(&mut sample(), open);
        let start = Instant::now();
        for _ in 0..20 {
            load.add_with(&mut sample(), open);
        }
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn addresses_read_like_nvidias() {
        let address = PciAddress {
            bus: 0xC1,
            device: 2,
            function: 0,
        };
        assert_eq!(bus_id(address), "00000000:C1:02.0");
    }

    /// On a PC with an NVIDIA GPU: its address leads to it in the driver.
    #[test]
    fn a_real_nvidia_gpu_reports_a_load() {
        let Some(gpu) = crate::gpu::adapters()
            .unwrap_or_default()
            .into_iter()
            .find(|a| a.vendor_id == 0x10de)
        else {
            return;
        };
        let (Some(address), Some(driver)) =
            (crate::gpu_perf::pci_address(&gpu.luid), Driver::open())
        else {
            return;
        };
        let start = Instant::now();
        let load = driver.load(address);
        println!(
            "{} at {address:?}: {load:?} in {:?}",
            gpu.name,
            start.elapsed()
        );
        assert!(load.is_some_and(|l| (0.0..=100.0).contains(&l)));
    }
}
