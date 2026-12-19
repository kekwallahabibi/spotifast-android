#![forbid(unsafe_code)]

pub mod image {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RgbaImage {
        pub width: u32,
        pub height: u32,
        pub pixels: Vec<u8>,
    }
}
