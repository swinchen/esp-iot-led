#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_unopt_stack_frames)]

use core::num::ParseIntError;
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_net::{Runner, StackResources};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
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
use picoserve::response::{File, StatusCode};
use picoserve::routing::{get_service, post};
use smart_leds::{RGB8, SmartLedsWriteAsync};
use static_cell::StaticCell;

extern crate alloc;

enum LedCommand {
    Toggle(),
    SetColor(RGB8),
}

static SIGNAL: Signal<CriticalSectionRawMutex, LedCommand> = Signal::new();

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

    // app + DHCP + DNS
    const MAX_SOCKETS: usize = 3;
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

    let app = picoserve::Router::new()
        .route("/", get_service(File::html(include_str!("../index.html"))))
        .route(
            "/toggle",
            post(|| async {
                SIGNAL.signal(LedCommand::Toggle());
                StatusCode::new(204)
            }),
        )
        .route(
            "/color",
            post(|body: alloc::string::String| async move {
                let color = parse_color_post(&body).unwrap_or_default();
                SIGNAL.signal(LedCommand::SetColor(color));
                StatusCode::new(204)
            }),
        );

    let config = &picoserve::Config::const_default();
    let mut http_buffer = [0; 2048];
    let mut tcp_rx_buffer = [0; 1536];
    let mut tcp_tx_buffer = [0; 1536];
    picoserve::Server::new(&app, config, &mut http_buffer)
        .listen_and_serve(1, stack, 80, &mut tcp_rx_buffer, &mut tcp_tx_buffer)
        .await
        .into_never()
}

#[embassy_executor::task]
async fn led_task(mut led: RmtSmartLed) {
    let mut led_is_on = false;
    const LED_OFF_COLOR: RGB8 = RGB8 { r: 0, g: 0, b: 0 };
    let mut led_on_color: RGB8 = RGB8 {
        r: 0xF7,
        g: 0x4C,
        b: 0,
    };

    loop {
        let cmd = SIGNAL.wait().await;
        match cmd {
            LedCommand::Toggle() => {
                info!("Toggling LED");
                led_is_on = !led_is_on;
            }
            LedCommand::SetColor(led_color) => {
                led_on_color = led_color;
            }
        }
        let color = match led_is_on {
            true => led_on_color,
            false => LED_OFF_COLOR,
        };
        led.write([color].into_iter()).await.ok();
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

fn parse_color_post(body: &str) -> Result<RGB8, ParseIntError> {
    let body = body.trim_start_matches("color=%23");
    let v = u32::from_str_radix(body, 16)?;
    Ok(RGB8 {
        r: (v >> 16) as u8,
        g: (v >> 8) as u8,
        b: v as u8,
    })
}
