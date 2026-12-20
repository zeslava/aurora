use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use sysinfo::{Pid, System};

/// Расхождение, начиная с которого считаем сегмент рассинхронизированным. Мельче — это
/// округление длительностей ffmpeg, оно на буфер плеера не влияет.
const DRIFT_TOLERANCE_SECONDS: f64 = 0.5;

/// Счётчик расхождений между картой сегментов и тем, что реально выдал ffmpeg.
///
/// Глобальный, а не поле `MetricsCollector`: пишет его фоновая задача глубоко в транскодере,
/// протаскивать туда состояние приложения ради одного счётчика незачем.
pub static SEGMENT_DRIFT: SegmentDrift = SegmentDrift::new();

pub struct SegmentDrift {
    checked: AtomicU64,
    mismatched: AtomicU64,
    worst_delta_ms: AtomicU64,
}

impl SegmentDrift {
    const fn new() -> Self {
        Self {
            checked: AtomicU64::new(0),
            mismatched: AtomicU64::new(0),
            worst_delta_ms: AtomicU64::new(0),
        }
    }

    /// Учитывает одну проверку. Возвращает величину расхождения, если оно превысило допуск.
    pub fn record(&self, expected: f64, actual: f64) -> Option<f64> {
        self.checked.fetch_add(1, Ordering::Relaxed);
        let delta = (expected - actual).abs();
        if !delta.is_finite() || delta < DRIFT_TOLERANCE_SECONDS {
            return None;
        }
        self.mismatched.fetch_add(1, Ordering::Relaxed);
        self.worst_delta_ms
            .fetch_max((delta * 1000.0) as u64, Ordering::Relaxed);
        Some(delta)
    }

    pub fn snapshot(&self) -> SegmentDriftMetrics {
        SegmentDriftMetrics {
            checked: self.checked.load(Ordering::Relaxed),
            mismatched: self.mismatched.load(Ordering::Relaxed),
            worst_delta_ms: self.worst_delta_ms.load(Ordering::Relaxed),
        }
    }
}

/// Инвариант нарезки: `mismatched > 0` — это баг, даже если жалоб нет.
#[derive(Debug, Clone, Serialize)]
pub struct SegmentDriftMetrics {
    /// Сколько сегментов сверено с картой
    pub checked: u64,
    /// Сколько из них разошлись с картой сильнее допуска
    pub mismatched: u64,
    /// Худшее расхождение в миллисекундах
    pub worst_delta_ms: u64,
}

/// Границы бакетов гистограмм времени, в секундах. Log-шкала: нас интересуют и «< 1 с»
/// (кэш), и «~67 с» (sweep), и «> 300 с» (патология) — линейная шкала либо схлопнула бы
/// быстрый хвост, либо потребовала бы тысяч бакетов.
const TIME_BUCKETS_SECONDS: [f64; 9] = [0.1, 1.0, 5.0, 15.0, 60.0, 120.0, 300.0, 600.0, 1800.0];

/// Гистограмма длительностей: счёт по бакетам + общее число и сумма. Гистограмма, а не
/// последнее-значение: p95 требует распределения (задача 6, метрика (2)).
pub struct Histogram {
    buckets: [AtomicU64; TIME_BUCKETS_SECONDS.len()],
    count: AtomicU64,
    sum_ms: AtomicU64,
}

impl Histogram {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; TIME_BUCKETS_SECONDS.len()],
            count: AtomicU64::new(0),
            sum_ms: AtomicU64::new(0),
        }
    }

    pub fn observe(&self, elapsed: std::time::Duration) {
        let secs = elapsed.as_secs_f64();
        // Значение ≥ последней границы — в последний бакет (семантика [`HistogramSnapshot`]).
        // `unwrap_or(len())` здесь паниковал бы на индексе len (гистограмм из 9 элементов —
        // на любой длительности ≥ 1800 с), а очередь prewarm на уже существующей библиотеке
        // упирается в такие значения с первого же файла.
        let idx = TIME_BUCKETS_SECONDS
            .iter()
            .position(|&b| secs < b)
            .unwrap_or(TIME_BUCKETS_SECONDS.len() - 1);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_ms
            .fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> HistogramSnapshot {
        HistogramSnapshot {
            bounds_seconds: TIME_BUCKETS_SECONDS.to_vec(),
            counts: self
                .buckets
                .iter()
                .map(|b| b.load(Ordering::Relaxed))
                .collect(),
            count: self.count.load(Ordering::Relaxed),
            sum_ms: self.sum_ms.load(Ordering::Relaxed),
        }
    }
}

/// Снимок гистограммы: `counts[i]` — сколько замеров попало в бакет с границей
/// `bounds_seconds[i]` (значение ≥ последней границы — в последний бакет).
#[derive(Debug, Clone, Serialize)]
pub struct HistogramSnapshot {
    pub bounds_seconds: Vec<f64>,
    pub counts: Vec<u64>,
    pub count: u64,
    pub sum_ms: u64,
}

/// Метрики построения карт сегментов (задача 6). Глобальные, по образцу [`SEGMENT_DRIFT`]:
/// пишут их HTTP-запросы, prewarm-цикл и builder-задачи из разных модулей.
///
/// Четыре метрики, разделённые по назначению и НЕ смешиваемые:
/// (1) cache hit плейлиста — только первоначальная проверка HTTP-запроса (dedup-hit после
///     захвата guard'а — не пользовательский cache hit);
/// (2) время готовности карты — три гистограммы: ожидание в очереди prewarm, длительность
///     построения, пользовательская латентность плейлиста;
/// (3) повторные sweep'и — process-wide счётчик + per-file счётчик в реестре flights
///     (server.rs); здесь — суммарные счётчики повторов и fallback-построений;
/// (4) `ffprobe_timeout_kills` — в [`crate::ffmpeg::FFPROBE_TIMEOUT_KILLS`].
pub static SEGMENT_METRICS: SegmentMetrics = SegmentMetrics::new();

pub struct SegmentMetrics {
    playlist_cache_hits: AtomicU64,
    playlist_cache_misses: AtomicU64,
    /// Scan'ы copy-ветки (keyframe-sweep), process-wide, без маркерного фильтра.
    sweeps_total: AtomicU64,
    /// Scan'ы, где per-file счётчик реестра flights уже был ≥ 1 (повтор под тем же ключом).
    sweep_repeats_total: AtomicU64,
    /// Построения, ушедшие в fallback (copy-построение упало → grid).
    fallback_builds_total: AtomicU64,
    /// (a) Ожидание в очереди prewarm: created_at файла → старт построения.
    queue_wait: Histogram,
    /// (b) Длительность построения: старт → save.
    build_time: Histogram,
    /// (c) Пользовательская латентность плейлиста: запрос → ответ.
    playlist_latency: Histogram,
}

impl SegmentMetrics {
    const fn new() -> Self {
        Self {
            playlist_cache_hits: AtomicU64::new(0),
            playlist_cache_misses: AtomicU64::new(0),
            sweeps_total: AtomicU64::new(0),
            sweep_repeats_total: AtomicU64::new(0),
            fallback_builds_total: AtomicU64::new(0),
            queue_wait: Histogram::new(),
            build_time: Histogram::new(),
            playlist_latency: Histogram::new(),
        }
    }

    /// Точка учёта метрики (1): только первоначальная проверка HTTP-запроса.
    pub fn note_playlist_cache(&self, hit: bool) {
        if hit {
            self.playlist_cache_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.playlist_cache_misses.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn note_sweep(&self, repeat: bool) {
        self.sweeps_total.fetch_add(1, Ordering::Relaxed);
        if repeat {
            self.sweep_repeats_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn note_fallback_build(&self) {
        self.fallback_builds_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Метрика (2a): ожидание в очереди prewarm (created_at → старт построения).
    pub fn note_queue_wait(&self, elapsed: std::time::Duration) {
        self.queue_wait.observe(elapsed);
    }

    /// Метрика (2b): длительность построения (старт → save).
    pub fn note_build_time(&self, elapsed: std::time::Duration) {
        self.build_time.observe(elapsed);
    }

    /// Метрика (2c): пользовательская латентность плейлиста (запрос → ответ).
    pub fn note_playlist_latency(&self, elapsed: std::time::Duration) {
        self.playlist_latency.observe(elapsed);
    }

    pub fn snapshot(&self) -> SegmentMetricsSnapshot {
        SegmentMetricsSnapshot {
            playlist_cache_hits: self.playlist_cache_hits.load(Ordering::Relaxed),
            playlist_cache_misses: self.playlist_cache_misses.load(Ordering::Relaxed),
            sweeps_total: self.sweeps_total.load(Ordering::Relaxed),
            sweep_repeats_total: self.sweep_repeats_total.load(Ordering::Relaxed),
            fallback_builds_total: self.fallback_builds_total.load(Ordering::Relaxed),
            queue_wait: self.queue_wait.snapshot(),
            build_time: self.build_time.snapshot(),
            playlist_latency: self.playlist_latency.snapshot(),
            ffprobe_timeout_kills: crate::ffmpeg::FFPROBE_TIMEOUT_KILLS.load(Ordering::Relaxed),
        }
    }
}

/// Снимок метрик построения карт сегментов для `/api/metrics`.
#[derive(Debug, Clone, Serialize)]
pub struct SegmentMetricsSnapshot {
    pub playlist_cache_hits: u64,
    pub playlist_cache_misses: u64,
    pub sweeps_total: u64,
    pub sweep_repeats_total: u64,
    pub fallback_builds_total: u64,
    /// (a) Ожидание в очереди prewarm
    pub queue_wait: HistogramSnapshot,
    /// (b) Длительность построения
    pub build_time: HistogramSnapshot,
    /// (c) Пользовательская латентность плейлиста
    pub playlist_latency: HistogramSnapshot,
    /// Метрика (4): ffprobe, убитый по таймауту
    pub ffprobe_timeout_kills: u64,
}

/// Метрики процесса
#[derive(Debug, Clone, Serialize)]
pub struct ProcessMetrics {
    /// Использование памяти в байтах
    pub memory_bytes: u64,
    /// Использование памяти в мегабайтах
    pub memory_mb: f64,
    /// Использование CPU в процентах
    pub cpu_percent: f64,
    /// Количество открытых файловых дескрипторов
    pub open_files: Option<u64>,
    /// Время работы процесса в секундах
    pub uptime_seconds: u64,
    /// Количество потоков
    pub threads: Option<usize>,
}

/// Системные метрики
#[derive(Debug, Clone, Serialize)]
pub struct SystemMetrics {
    /// Общая память системы в байтах
    pub total_memory_bytes: u64,
    /// Общая память системы в мегабайтах
    pub total_memory_mb: f64,
    /// Используемая память системы в байтах
    pub used_memory_bytes: u64,
    /// Используемая память системы в мегабайтах
    pub used_memory_mb: f64,
    /// Свободная память системы в байтах
    pub free_memory_bytes: u64,
    /// Свободная память системы в мегабайтах
    pub free_memory_mb: f64,
    /// Использование памяти системой в процентах
    pub memory_percent: f64,
    /// Общее количество CPU
    pub cpu_count: usize,
    /// Средняя загрузка CPU в процентах
    pub cpu_usage_percent: f64,
}

/// Полные метрики
#[derive(Debug, Clone, Serialize)]
pub struct Metrics {
    /// Метрики процесса
    pub process: ProcessMetrics,
    /// Системные метрики
    pub system: SystemMetrics,
    /// Расхождения нарезки сегментов
    pub segment_drift: SegmentDriftMetrics,
    /// Метрики построения карт сегментов (задача 6)
    pub segment_maps: SegmentMetricsSnapshot,
    /// Время сбора метрик (Unix timestamp)
    pub timestamp: u64,
}

/// Менеджер метрик
pub struct MetricsCollector {
    system: Arc<Mutex<System>>,
    process_id: Pid,
    start_time: Instant,
}

impl MetricsCollector {
    pub fn new() -> Self {
        let mut system = System::new_all();
        system.refresh_all();

        let process_id = Pid::from(std::process::id() as usize);

        Self {
            system: Arc::new(Mutex::new(system)),
            process_id,
            start_time: Instant::now(),
        }
    }

    /// Обновить метрики системы
    pub fn refresh(&self) {
        let mut system = self.system.lock().unwrap();
        system.refresh_all();
        system.refresh_process(self.process_id);
    }

    /// Собрать метрики процесса
    pub fn collect_process_metrics(&self) -> Option<ProcessMetrics> {
        let system = self.system.lock().unwrap();

        if let Some(process) = system.process(self.process_id) {
            let memory_bytes = process.memory();
            let memory_mb = memory_bytes as f64 / 1024.0 / 1024.0;
            let cpu_percent = process.cpu_usage() as f64;
            let uptime_seconds = self.start_time.elapsed().as_secs();

            // Количество открытых файлов недоступно в sysinfo 0.30
            let open_files = None;

            Some(ProcessMetrics {
                memory_bytes,
                memory_mb,
                cpu_percent,
                open_files,
                uptime_seconds,
                threads: None, // sysinfo не предоставляет эту информацию напрямую
            })
        } else {
            None
        }
    }

    /// Собрать системные метрики
    pub fn collect_system_metrics(&self) -> SystemMetrics {
        let system = self.system.lock().unwrap();

        let total_memory_bytes = system.total_memory();
        let total_memory_mb = total_memory_bytes as f64 / 1024.0 / 1024.0;
        let used_memory_bytes = system.used_memory();
        let used_memory_mb = used_memory_bytes as f64 / 1024.0 / 1024.0;
        let free_memory_bytes = system.free_memory();
        let free_memory_mb = free_memory_bytes as f64 / 1024.0 / 1024.0;
        let memory_percent = (used_memory_bytes as f64 / total_memory_bytes as f64) * 100.0;

        let cpu_count = system.cpus().len();
        let cpu_usage_percent = system.global_cpu_info().cpu_usage() as f64;

        SystemMetrics {
            total_memory_bytes,
            total_memory_mb,
            used_memory_bytes,
            used_memory_mb,
            free_memory_bytes,
            free_memory_mb,
            memory_percent,
            cpu_count,
            cpu_usage_percent,
        }
    }

    /// Собрать все метрики
    pub fn collect_all(&self) -> Option<Metrics> {
        self.refresh();

        let process_metrics = self.collect_process_metrics()?;
        let system_metrics = self.collect_system_metrics();

        Some(Metrics {
            process: process_metrics,
            system: system_metrics,
            segment_drift: SEGMENT_DRIFT.snapshot(),
            segment_maps: SEGMENT_METRICS.snapshot(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        })
    }
}

impl Default for MetricsCollector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn drift_counts_only_deviations_beyond_tolerance() {
        let drift = SegmentDrift::new();

        // Округление длительностей ffmpeg — не рассинхрон.
        assert_eq!(drift.record(6.0, 6.04), None);
        // 2.5 c на сегменте — ровно то, с чего начинался накопленный сдвиг в hls-муксере.
        assert_eq!(drift.record(6.0, 8.5), Some(2.5));
        assert_eq!(drift.record(6.0, f64::NAN), None);

        let snapshot = drift.snapshot();
        assert_eq!(snapshot.checked, 3);
        assert_eq!(snapshot.mismatched, 1);
        assert_eq!(snapshot.worst_delta_ms, 2500);
    }

    /// Бакеты гистограмм: граница бакета — верхняя exclusive; значение ровно на границе
    /// попадает в следующий бакет; значение ≥ последней границы (1800 с) — в последний
    /// бакет, без паники по индексу (P0: prewarm на уже существующей библиотеке упирается в
    /// длительности ≥ 1800 с с первого же файла).
    #[test]
    fn histogram_buckets_boundaries_and_overflow() {
        let h = Histogram::new();

        // Верхняя граница бакета exclusive: 0.1 с < 0.1 нет, 0.099 с — в первый бакет.
        h.observe(Duration::from_millis(99));
        // Ровно на границе — в следующий бакет.
        h.observe(Duration::from_millis(100));
        // Последняя граница ровно на ней — последний бакет (не паника).
        h.observe(Duration::from_secs(1800));
        // Заранее за последней границей — тоже последний бакет.
        h.observe(Duration::from_secs(36_000));

        let snap = h.snapshot();
        assert_eq!(snap.count, 4);
        assert_eq!(snap.counts[0], 1, "99 мс — первый бакет");
        assert_eq!(
            snap.counts[1], 1,
            "100 мс — второй бакет (граница exclusive)"
        );
        assert_eq!(snap.counts[8], 2, "≥ последней границы — в последний бакет");
        let total: u64 = snap.counts.iter().sum();
        assert_eq!(total, 4, "наблюдения не теряются между бакетами");
    }
}
