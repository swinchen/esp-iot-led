#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_unopt_stack_frames)]

use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::{Runner, Stack, StackResources};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::watch::Watch;
use embassy_time::{Duration, Timer};
use esp_backtrace as _;
use esp_hal::Async;
use esp_hal::clock::CpuClock;
use esp_hal::rmt::Rmt;
use esp_hal::rng::Rng;
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal_smartled::{RmtSmartLeds, WS2812B_TIMING, buffer_size, color_order};
use esp_println as _;
use esp_radio::wifi::AuthenticationMethodConfig::Wpa2Personal;
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{ControllerConfig, Interface, WifiController};
use picoserve::extract::Form;
use picoserve::io::Write;
use picoserve::response::sse::{EventSource, EventStream, EventWriter};
use picoserve::response::{File, StatusCode};
use picoserve::routing::{PathRouter, get, get_service, post};
use smart_leds::{RGB8, SmartLedsWriteAsync};
use static_cell::StaticCell;

extern crate alloc;

/// Number of concurrent HTTP connections (each one is a separate server task).
const WEB_TASK_POOL_SIZE: usize = 8;

/// HTTP server sockets + DHCP + DNS.
const MAX_SOCKETS: usize = WEB_TASK_POOL_SIZE + 2;

/// One receiver per possible SSE connection, plus one for the LED task.
/// Since every SSE stream occupies a server task, receivers can never run out.
const STATE_RECEIVERS: usize = WEB_TASK_POOL_SIZE + 1;

/// Interval between SSE keepalives; must be well below the 45 s socket timeout.
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
struct LedState {
    on: bool,
    color: RGB8,
}

/// Single source of truth for the LED. HTTP handlers modify it, the LED task
/// and every SSE stream watch it.
static STATE: Watch<CriticalSectionRawMutex, LedState, STATE_RECEIVERS> =
    Watch::new_with(LedState {
        on: false,
        color: RGB8 {
            r: 0xF7,
            g: 0x4C,
            b: 0,
        },
    });

static SERVER_CONFIG: picoserve::Config = picoserve::Config::const_default();

const BUFFER_SIZE: usize = buffer_size::<RGB8>(1);
type RmtSmartLed = RmtSmartLeds<'static, BUFFER_SIZE, Async, RGB8, color_order::Grb>;

// This creates a default app-descriptor required by the esp-idf bootloader.
// For more information see: <https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/app_image_format.html#application-description>
esp_bootloader_esp_idf::esp_app_desc!();

#[allow(
    clippy::large_unopt_stack_frames,
    reason = "it's not unusual to allocate larger buffers etc. in main"
)]
#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    // generator version: 2.0.0
    // generator parameters: -o esp32c6 -o esp32c6-wroom-1 -o unstable-hal -o alloc -o embassy -o wifi -o defmt -o esp-backtrace -o vscode

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 65536);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0, peripherals.FROM_CPU_INTR0);

    info!("Embassy initialized!");

    let frequency = Rate::from_mhz(80);
    let rmt = Rmt::new(peripherals.RMT, frequency).unwrap().into_async();
    let led = RmtSmartLed::new(WS2812B_TIMING, rmt.channel0, peripherals.GPIO8, frequency).unwrap();
    spawner.spawn(led_task(led).unwrap());

    let ssid = env!("SSID");
    let password = env!("PASSWORD");
    let wifi_config =
        ControllerConfig::default().with_initial_config(esp_radio::wifi::Config::Station(
            StationConfig::default()
                .with_ssid(ssid.try_into().unwrap())
                .with_authentication(Wpa2Personal(password.try_into().unwrap())),
        ));
    let controller = esp_radio::wifi::WifiController::new(peripherals.WIFI, wifi_config)
        .expect("Failed to initialize Wi-Fi controller");
    spawner.spawn(connection_task(controller).unwrap());

    let resources = {
        static RESOURCES: StaticCell<StackResources<MAX_SOCKETS>> = StaticCell::new();
        RESOURCES.init(StackResources::new())
    };
    let wifi_interface = esp_radio::wifi::Interface::station();
    let rng = Rng::new();
    let (stack, runner) = embassy_net::new(
        wifi_interface,
        embassy_net::Config::dhcpv4(Default::default()),
        resources,
        (rng.random() as u64) << 32 | rng.random() as u64,
    );
    spawner.spawn(net_task(runner).unwrap());

    stack.wait_config_up().await;

    let address = stack.config_v4().unwrap().address.address();
    info!("Connect to: {}", address);

    for task_id in 0..WEB_TASK_POOL_SIZE {
        spawner.spawn(web_task(task_id, stack).unwrap());
    }

    loop {
        Timer::after(Duration::from_secs(3600)).await;
    }
}

fn make_app() -> picoserve::Router<impl PathRouter> {
    picoserve::Router::new()
        .route("/", get_service(File::html(include_str!("../index.html"))))
        .route("/events", get(|| async { EventStream(StateEvents) }))
        .route(
            "/toggle",
            post(|| async {
                STATE.sender().send_modify(|state| {
                    if let Some(state) = state {
                        state.on = !state.on;
                    }
                });
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/color",
            post(|Form(form): Form<ColorForm>| async move {
                let color = parse_hex_color(&form.color)
                    .ok_or((StatusCode::BAD_REQUEST, "Expected color as #rrggbb\n"))?;
                STATE.sender().send_modify(|state| {
                    if let Some(state) = state {
                        state.color = color;
                    }
                });
                Ok::<_, (StatusCode, &'static str)>(StatusCode::NO_CONTENT)
            }),
        )
}

#[allow(
    clippy::large_unopt_stack_frames,
    reason = "connection buffers live in the statically allocated task future"
)]
#[embassy_executor::task(pool_size = WEB_TASK_POOL_SIZE)]
async fn web_task(task_id: usize, stack: Stack<'static>) -> ! {
    let app = make_app();
    let mut http_buffer = [0; 2048];
    let mut tcp_rx_buffer = [0; 1536];
    let mut tcp_tx_buffer = [0; 1536];
    picoserve::Server::new(&app, &SERVER_CONFIG, &mut http_buffer)
        .listen_and_serve(task_id, stack, 80, &mut tcp_rx_buffer, &mut tcp_tx_buffer)
        .await
        .into_never()
}

#[derive(serde::Deserialize)]
struct ColorForm {
    color: alloc::string::String,
}

/// Streams the LED state to a client: once on connect, then on every change.
struct StateEvents;

impl EventSource for StateEvents {
    async fn write_events<W: Write>(self, mut writer: EventWriter<'_, W>) -> Result<(), W::Error> {
        let Some(mut receiver) = STATE.receiver() else {
            warn!("No free state receivers for SSE client");
            return Ok(());
        };
        let mut state = receiver.get().await;
        loop {
            let RGB8 { r, g, b } = state.color;
            writer
                .write_event(
                    "state",
                    format_args!(
                        "{{\"on\":{},\"color\":\"#{:02x}{:02x}{:02x}\"}}",
                        state.on, r, g, b
                    ),
                )
                .await?;
            writer.flush().await?;

            state = loop {
                match select(receiver.changed(), Timer::after(SSE_KEEPALIVE)).await {
                    Either::First(new_state) => break new_state,
                    Either::Second(()) => writer.write_keepalive().await?,
                }
            };
        }
    }
}

#[embassy_executor::task]
async fn led_task(mut led: RmtSmartLed) {
    const LED_OFF_COLOR: RGB8 = RGB8 { r: 0, g: 0, b: 0 };
    let mut receiver = STATE
        .receiver()
        .expect("STATE has a receiver reserved for the LED task");
    let mut state = receiver.get().await;

    loop {
        let color = if state.on { state.color } else { LED_OFF_COLOR };
        led.write([color].into_iter()).await.ok();
        state = receiver.changed().await;
        info!(
            "LED {} #{:02x}{:02x}{:02x}",
            if state.on { "on" } else { "off" },
            state.color.r,
            state.color.g,
            state.color.b
        );
    }
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, Interface>) {
    runner.run().await
}

#[embassy_executor::task]
async fn connection_task(mut controller: WifiController<'static>) {
    info!("Starting connection task");
    loop {
        match controller.connect_async().await {
            Ok(_) => {
                info!("Connected to AP");
                controller.wait_for_disconnect_async().await.ok();
                info!("Disconnected from AP");
            }
            Err(e) => warn!("Couldn't connect to AP: {:?}", e),
        }
        Timer::after(Duration::from_secs(2)).await;
    }
}

/// Parses `#rrggbb` (the leading `#` is optional).
fn parse_hex_color(s: &str) -> Option<RGB8> {
    let hex = s.trim().strip_prefix('#').unwrap_or(s.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some(RGB8 {
        r: (v >> 16) as u8,
        g: (v >> 8) as u8,
        b: v as u8,
    })
}
