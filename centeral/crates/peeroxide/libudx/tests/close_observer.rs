#![deny(clippy::all)]

mod common;

use std::time::Duration;

use common::create_connected_pair;
use libudx::UdxRuntime;

#[tokio::test]
async fn control_close_observer_does_not_consume_stream_signal() {
    let runtime = UdxRuntime::new().expect("runtime");
    let (mut first, second, _first_socket, _second_socket) = create_connected_pair(&runtime).await;
    let control = first.control();
    let closed = tokio::spawn(async move { control.closed().await });
    let stream_closed = first.take_close_receiver().expect("stream close receiver");

    first.destroy().await.expect("destroy first");
    tokio::time::timeout(Duration::from_secs(1), closed)
        .await
        .expect("control close observer timed out")
        .expect("observer task");
    tokio::time::timeout(Duration::from_secs(1), stream_closed)
        .await
        .expect("stream close signal timed out")
        .expect("stream close signal dropped");

    second.destroy().await.expect("destroy second");
}
