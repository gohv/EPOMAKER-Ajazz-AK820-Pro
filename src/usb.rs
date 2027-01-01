/// Direct USB control transfer implementation for the AK820 Pro.
/// Uses rusb (libusb) to detach the kernel driver and send SET_REPORT directly.
/// The kernel's hid-generic driver interferes with feature reports, so we must
/// bypass it via libusb.

use anyhow::{bail, Context, Result};
use rusb::{DeviceHandle, GlobalContext};
use std::time::Duration;

use crate::protocol::*;

const CONTROL_INTERFACE: u8 = 3;
const DATA_INTERFACE: u8 = 2;
const DATA_EP_OUT: u8 = 0x03; // EP3 OUT on interface 2
const TIMEOUT: Duration = Duration::from_millis(1000);

// LCD uploads. A chunk takes ~90 ms to write to flash, the last one ~350 ms.
// The firmware gives up on an upload after 2 s without a complete chunk.
const CHUNK_ACK_TIMEOUT: Duration = Duration::from_millis(1800);
const ALIGN_ACK_TIMEOUT: Duration = Duration::from_millis(200);
const UPLOAD_ABORT_DELAY: Duration = Duration::from_millis(2200);

// USB HID Class request codes
const HID_SET_REPORT: u8 = 0x09;
const HID_GET_REPORT: u8 = 0x01;

// Report type: Feature = 3
const HID_FEATURE_REPORT: u16 = 0x0300;

// Short timeout for GET_REPORT handshake — device may STALL, that's OK
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(100);

pub struct UsbDevice {
    handle: DeviceHandle<GlobalContext>,
    iface: u8,
    data_iface_claimed: bool,
    data_ep_in: u8,
    data_aligned: bool,
    model: &'static Model,
}

impl UsbDevice {
    pub fn open() -> Result<Self> {
        let iface = std::env::var("AK820_IFACE")
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(CONTROL_INTERFACE);

        let (device, model) = rusb::devices()?
            .iter()
            .find_map(|d| {
                let desc = d.device_descriptor().ok()?;
                find_model(desc.vendor_id(), desc.product_id()).map(|m| (d, m))
            })
            .ok_or_else(|| anyhow::anyhow!(
                "AK820 Pro not found (VID {:04x}, PID {}). Is it connected via USB cable?",
                VENDOR_ID, supported_pids()
            ))?;

        let handle = device.open().context("Failed to open USB device")?;

        // Detach kernel driver if attached (required — hid-generic blocks feature reports)
        if handle.kernel_driver_active(iface)? {
            handle.detach_kernel_driver(iface)
                .context("Failed to detach kernel driver")?;
            eprintln!("Detached kernel driver from interface {}", iface);
        }

        handle.claim_interface(iface)
            .context(format!("Failed to claim interface {}", iface))?;

        eprintln!("Connected to {} [{:04x}] (interface {})", model.name, model.pid, iface);
        Ok(Self { handle, iface, data_iface_claimed: false, data_ep_in: 0, data_aligned: false, model })
    }

    pub fn model(&self) -> &'static Model {
        self.model
    }

    /// Claim interface 2 for sustained image transfers (LCD loop).
    /// Call once before repeated upload_image calls.
    pub fn claim_data_interface(&mut self) -> Result<()> {
        if self.data_iface_claimed {
            return Ok(());
        }
        let data_iface = DATA_INTERFACE;
        self.data_ep_in = self.find_data_ep_in()?;
        if self.handle.kernel_driver_active(data_iface).unwrap_or(false) {
            self.handle.detach_kernel_driver(data_iface)
                .context("Failed to detach kernel driver from data interface")?;
        }
        self.handle.claim_interface(data_iface)
            .context(format!("Failed to claim data interface {}", data_iface))?;
        self.data_iface_claimed = true;
        Ok(())
    }

    /// Find the interrupt IN endpoint that carries the chunk ACKs.
    fn find_data_ep_in(&self) -> Result<u8> {
        let config = self.handle.device().active_config_descriptor()
            .context("Failed to read USB configuration")?;
        let ep = config.interfaces()
            .filter(|i| i.number() == DATA_INTERFACE)
            .flat_map(|i| i.descriptors())
            .flat_map(|d| d.endpoint_descriptors())
            .find(|e| e.direction() == rusb::Direction::In
                && e.transfer_type() == rusb::TransferType::Interrupt)
            .map(|e| e.address());
        ep.ok_or_else(|| anyhow::anyhow!("Data interface {} has no interrupt IN endpoint", DATA_INTERFACE))
    }

    /// Send a HID SET_REPORT(Feature) via USB control transfer.
    /// No GET_REPORT — it corrupts EP0 state on this device.
    fn send_feature(&self, data: &[u8; PACKET_LENGTH]) -> Result<()> {
        let report_id = data[0];

        if std::env::var("AK820_DEBUG").is_ok() {
            eprint!("  TX [{}]: ", PACKET_LENGTH);
            for (i, b) in data.iter().enumerate() {
                if i > 0 && i % 16 == 0 { eprint!("\n          "); }
                eprint!("{:02x} ", b);
            }
            eprintln!();
        }

        let request_type = rusb::request_type(
            rusb::Direction::Out,
            rusb::RequestType::Class,
            rusb::Recipient::Interface,
        );
        let w_value = HID_FEATURE_REPORT | (report_id as u16);

        self.handle.write_control(
            request_type,
            HID_SET_REPORT,
            w_value,
            self.iface as u16,
            data,
            TIMEOUT,
        ).context("SET_REPORT failed")?;

        // GET_REPORT handshake — only for control report ID 0x04.
        // The device firmware needs this to advance its state machine.
        // Mode data packets use mode value as report ID — device doesn't
        // support GET_REPORT for those and will crash if we try too many.
        if report_id == crate::protocol::REPORT_ID {
            let read_request_type = rusb::request_type(
                rusb::Direction::In,
                rusb::RequestType::Class,
                rusb::Recipient::Interface,
            );
            let mut rbuf = [0u8; PACKET_LENGTH];
            rbuf[0] = report_id;
            let _ = self.handle.read_control(
                read_request_type,
                HID_GET_REPORT,
                w_value,
                self.iface as u16,
                &mut rbuf,
                HANDSHAKE_TIMEOUT,
            );
        }

        // Small delay for device to process
        std::thread::sleep(Duration::from_millis(10));

        Ok(())
    }

    fn transaction(
        &self,
        preamble: &[u8; PACKET_LENGTH],
        data: &[u8; PACKET_LENGTH],
    ) -> Result<()> {
        self.send_feature(&start_packet())?;
        self.send_feature(preamble)?;
        self.send_feature(data)?;
        self.send_feature(&finish_packet())?;
        // Extra delay after full transaction for device processing
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }

    pub fn set_lighting(
        &self,
        mode: LightingMode,
        r: u8, g: u8, b: u8,
        rainbow: bool,
        brightness: u8,
        speed: u8,
        direction: Direction,
    ) -> Result<()> {
        let (actual_mode, actual_speed) = match mode {
            LightingMode::Off => (LightingMode::SingleOn, 0),
            LightingMode::Static => (LightingMode::Breath, 0),
            _ => (mode, speed),
        };
        let actual_brightness = if mode == LightingMode::Off { 0 } else { brightness };

        let data = mode_data_packet(actual_mode, r, g, b, rainbow, actual_brightness, actual_speed, direction);
        self.transaction(&mode_preamble_packet(), &data)
            .context("Failed to set lighting mode")
    }

    /// Upload a 128x128 RGB565 image to the LCD screen.
    /// `rgb565_data` must be exactly LCD_DATA_SIZE bytes (32768).
    /// For repeated uploads (LCD loop), call `claim_data_interface()` first.
    pub fn upload_image(&mut self, rgb565_data: &[u8]) -> Result<()> {
        assert_eq!(rgb565_data.len(), LCD_DATA_SIZE, "Image must be {} bytes", LCD_DATA_SIZE);

        // Claim interface 2 if not already held
        let need_release = !self.data_iface_claimed;
        if need_release {
            self.claim_data_interface()?;
        }

        let result = self.send_image(&image_payload(rgb565_data));
        if result.is_err() {
            // The packet counter is unknown now, so realign before the next upload.
            // Wait for the firmware to time out of this one first.
            self.data_aligned = false;
            std::thread::sleep(UPLOAD_ABORT_DELAY);
        }

        // Only release if we claimed it ourselves (one-off upload)
        if need_release {
            let _ = self.handle.release_interface(DATA_INTERFACE);
            let _ = self.handle.attach_kernel_driver(DATA_INTERFACE);
            self.data_iface_claimed = false;
        }
        result
    }

    /// Transaction: START → IMAGE_PREAMBLE → chunks, each ACKed → SAVE.
    /// No FINISH: it restarts the animation player.
    fn send_image(&mut self, payload: &[u8]) -> Result<()> {
        if !self.data_aligned {
            self.align_data_pipe()?;
            self.data_aligned = true;
        }

        let debug = std::env::var("AK820_DEBUG").is_ok();
        let total = payload.len() / IMAGE_CHUNK_SIZE;
        self.start_image(total as u16)?;
        for (i, chunk) in payload.chunks_exact(IMAGE_CHUNK_SIZE).enumerate() {
            self.send_chunk(chunk)
                .with_context(|| format!("LCD upload failed at chunk {}/{}", i + 1, total))?;
            if debug {
                eprintln!("  Chunk {}/{} acknowledged", i + 1, total);
            }
        }
        self.save_image()
    }

    /// Reset the keyboard's packet counter with a 3-chunk dummy upload.
    /// See `realign_packet_counter` for why this is needed.
    fn align_data_pipe(&self) -> Result<()> {
        self.start_image(3)?;
        let offset = realign_packet_counter(
            || self.write_data(&[0u8; PACKET_LENGTH]),
            || self.read_ack(ALIGN_ACK_TIMEOUT),
        )?;
        let Some(offset) = offset else {
            bail!("Keyboard did not acknowledge LCD data while aligning");
        };
        self.send_chunk(&[0u8; IMAGE_CHUNK_SIZE])?;
        self.save_image()?;
        if std::env::var("AK820_DEBUG").is_ok() {
            eprintln!("  LCD packet counter was off by {}", offset);
        }
        Ok(())
    }

    fn start_image(&self, chunks: u16) -> Result<()> {
        self.send_feature(&start_packet())?;
        self.send_feature(&image_preamble_packet(chunks))?;
        // The keyboard switches to its loading screen
        std::thread::sleep(Duration::from_millis(350));
        // Drop ACKs left unread by an earlier transfer
        for _ in 0..64 {
            if !self.read_ack(Duration::from_millis(10))? {
                break;
            }
        }
        Ok(())
    }

    fn save_image(&self) -> Result<()> {
        std::thread::sleep(Duration::from_millis(100));
        self.send_feature(&save_packet())?;
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }

    /// Send one chunk and wait until the keyboard has written it to flash.
    fn send_chunk(&self, chunk: &[u8]) -> Result<()> {
        for pkt in chunk.chunks(PACKET_LENGTH) {
            self.write_data(pkt)?;
        }
        if !self.read_ack(CHUNK_ACK_TIMEOUT)? {
            bail!("No acknowledgement from the keyboard");
        }
        Ok(())
    }

    fn write_data(&self, pkt: &[u8]) -> Result<()> {
        let n = self.handle.write_interrupt(DATA_EP_OUT, pkt, TIMEOUT)
            .context("Interrupt write failed")?;
        if n != pkt.len() {
            bail!("Short interrupt write ({} of {} bytes)", n, pkt.len());
        }
        Ok(())
    }

    /// Wait for a chunk ACK. Returns false on timeout.
    fn read_ack(&self, timeout: Duration) -> Result<bool> {
        let mut buf = [0u8; PACKET_LENGTH];
        match self.handle.read_interrupt(self.data_ep_in, &mut buf, timeout) {
            Ok(n) if buf[..n].starts_with(&IMAGE_ACK) => Ok(true),
            Ok(n) => bail!("Unexpected reply to LCD data: {:02x?}", &buf[..n.min(8)]),
            Err(rusb::Error::Timeout) => Ok(false),
            Err(e) => Err(e).context("Interrupt read failed"),
        }
    }

    /// Sync the keyboard's internal clock to the given time.
    /// Protocol: START → TIME_CONFIGURE → TIME_DATA → SAVE
    pub fn set_time(
        &self,
        year: u16, month: u8, day: u8,
        hour: u8, minute: u8, second: u8,
    ) -> Result<()> {
        self.send_feature(&start_packet())?;
        self.send_feature(&time_preamble_packet())?;
        self.send_feature(&time_data_packet(year, month, day, hour, minute, second))?;
        self.send_feature(&save_packet())?;
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }

    /// Write the settings block (sleep timer + key response time).
    /// Both values are always sent together; `key_response` is required on
    /// models that support it and must be None on models that don't.
    /// Protocol (from the official app): START → SETTINGS → DATA → SAVE
    pub fn set_settings(&self, sleep_time: SleepTime, key_response: Option<KeyResponse>) -> Result<()> {
        match (self.model.supports_key_response(), key_response) {
            (true, None) => bail!("{} needs a key response time with every settings write", self.model.name),
            (false, Some(_)) => bail!("Key response time isn't supported on {} [{:04x}]", self.model.name, self.model.pid),
            _ => {}
        }
        let data = settings_data_packet(self.model.settings, sleep_time, key_response);
        self.send_feature(&start_packet())?;
        self.send_feature(&settings_preamble_packet())?;
        self.send_feature(&data)?;
        self.send_feature(&save_packet())?;
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }
}

impl Drop for UsbDevice {
    fn drop(&mut self) {
        if self.data_iface_claimed {
            let _ = self.handle.release_interface(DATA_INTERFACE);
            let _ = self.handle.attach_kernel_driver(DATA_INTERFACE);
        }
        let _ = self.handle.release_interface(self.iface);
        let _ = self.handle.attach_kernel_driver(self.iface);
    }
}
