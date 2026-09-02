use std::hint::black_box;
use std::time::{Duration, Instant};

#[cfg(feature = "async-std")]
struct AsyncStdExecutor;

#[cfg(feature = "async-std")]
impl criterion::async_executor::AsyncExecutor for AsyncStdExecutor {
    fn block_on<T>(&self, future: impl std::future::Future<Output = T>) -> T {
        async_std::task::block_on(future)
    }
}
use criterion::{Criterion, criterion_group, criterion_main};
use hypercore::{Hypercore, HypercoreBuilder, HypercoreError, Storage};
use tempfile::{Builder as TempfileBuilder, TempDir};

fn bench_create_disk(c: &mut Criterion) {
    let mut group = c.benchmark_group("slow_call");
    group.measurement_time(Duration::from_secs(20));

    #[cfg(feature = "async-std")]
    group.bench_function("create_disk", move |b| {
        b.to_async(AsyncStdExecutor)
            .iter(|| create_hypercore("create"));
    });
    #[cfg(feature = "tokio")]
    group.bench_function("create_disk", move |b| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        b.to_async(&rt).iter(|| create_hypercore("create"));
    });
}

#[cfg(feature = "cache")]
async fn create_hypercore(name: &str) -> Result<(Hypercore, TempDir), HypercoreError> {
    let dir = TempfileBuilder::new().prefix(name).tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let storage = Storage::new_disk(&path, true).await?;
    let core = HypercoreBuilder::new(storage)
        .node_cache_options(hypercore::CacheOptionsBuilder::new())
        .build()
        .await?;
    Ok((core, dir))
}

#[cfg(not(feature = "cache"))]
async fn create_hypercore(name: &str) -> Result<(Hypercore, TempDir), HypercoreError> {
    let dir = TempfileBuilder::new().prefix(name).tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let storage = Storage::new_disk(&path, true).await?;
    let core = HypercoreBuilder::new(storage).build().await?;
    Ok((core, dir))
}

fn bench_write_disk(c: &mut Criterion) {
    let mut group = c.benchmark_group("slow_call");
    group.measurement_time(Duration::from_secs(20));

    #[cfg(feature = "async-std")]
    group.bench_function("write disk", |b| {
        b.to_async(AsyncStdExecutor).iter_custom(write_disk);
    });
    #[cfg(feature = "tokio")]
    group.bench_function("write disk", |b| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        b.to_async(&rt).iter_custom(write_disk);
    });
}

async fn write_disk(iters: u64) -> Duration {
    let (mut hypercore, dir) = create_hypercore("write").await.unwrap();
    let data = Vec::from("hello");
    let start = Instant::now();
    for _ in 0..iters {
        black_box(hypercore.append(&data).await.unwrap());
    }
    let elapsed = start.elapsed();
    drop(hypercore);
    drop(dir);
    elapsed
}

fn bench_read_disk(c: &mut Criterion) {
    let mut group = c.benchmark_group("slow_call");
    group.measurement_time(Duration::from_secs(20));

    #[cfg(feature = "async-std")]
    group.bench_function("read disk", |b| {
        b.to_async(AsyncStdExecutor).iter_custom(read_disk);
    });
    #[cfg(feature = "tokio")]
    group.bench_function("read disk", |b| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        b.to_async(&rt).iter_custom(read_disk);
    });
}

async fn read_disk(iters: u64) -> Duration {
    let (mut hypercore, dir) = create_hypercore("read").await.unwrap();
    let data = Vec::from("hello");
    for _ in 0..iters {
        hypercore.append(&data).await.unwrap();
    }
    let start = Instant::now();
    for i in 0..iters {
        black_box(hypercore.get(i).await.unwrap());
    }
    let elapsed = start.elapsed();
    drop(hypercore);
    drop(dir);
    elapsed
}

fn bench_clear_disk(c: &mut Criterion) {
    let mut group = c.benchmark_group("slow_call");
    group.measurement_time(Duration::from_secs(20));

    #[cfg(feature = "async-std")]
    group.bench_function("clear disk", |b| {
        b.to_async(AsyncStdExecutor).iter_custom(clear_disk);
    });
    #[cfg(feature = "tokio")]
    group.bench_function("clear disk", |b| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        b.to_async(&rt).iter_custom(clear_disk);
    });
}

#[allow(clippy::unit_arg)]
async fn clear_disk(iters: u64) -> Duration {
    let (mut hypercore, dir) = create_hypercore("clear").await.unwrap();
    let data = Vec::from("hello");
    for _ in 0..iters {
        hypercore.append(&data).await.unwrap();
    }
    let start = Instant::now();
    for i in 0..iters {
        black_box(hypercore.clear(i, i + 1).await.unwrap());
    }
    let elapsed = start.elapsed();
    drop(hypercore);
    drop(dir);
    elapsed
}

criterion_group!(
    benches,
    bench_create_disk,
    bench_write_disk,
    bench_read_disk,
    bench_clear_disk
);
criterion_main!(benches);
