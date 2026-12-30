//! Core library for ASUS ROG Crosshair X870E Motherboard 5-inch LCD Panels.

pub mod animation;
pub mod animation_catalog;
pub mod animation_convert;
pub mod animation_file;
pub mod animation_model;
pub mod protocol;
pub mod device;
pub mod display_options;
pub mod flash_backup;
pub mod hwmon;
pub mod jpeg_stream;
pub mod image;
pub mod catalog;

pub use device::{check_feature, Feature, HidChannel, LcdDevice, LcdError, UsbPort};
pub use display_options::DisplayOptions;
pub use rusb::Error as UsbError;
pub use protocol::{
    DisplayMode, HwLayout, LcdModel, CUSTOM_SLOT_COUNT, FRAME_BYTES_PER_PIXEL, FRAME_HEIGHT,
    FRAME_RAW_SIZE, FRAME_WIDTH, LCD_PRODUCT_ID, LCD_PRODUCT_ID_EXTREME, LCD_PRODUCT_ID_GLACIAL,
    PANEL_HEIGHT, PANEL_WIDTH, SUPPORTED_PRODUCT_IDS,
};
pub use hwmon::{HardwareMonitor, TelemetrySnapshot, SensorMetric};
pub use image::{
    calculate_crop_rect, crop_and_scale, encode_bgra_frame, encode_to_jpeg, load_and_prepare_jpeg, process_image,
    FitMode,
};
pub use catalog::{config_dir, thumbnails_dir, SlotCatalog, SlotEntry};
