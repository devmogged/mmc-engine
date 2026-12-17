use flate2::read::ZlibDecoder;
use pumpkin_protocol::{
    VarInt,
    java::{
        client::play::CCustomPayload,
        packet_encoder::{TCPNetworkEncoder, serialize_packet},
    },
};
use pumpkin_util::version::JavaMinecraftVersion;
use std::{error::Error, io::Read};

#[test]
fn reused_encoder_round_trips_a_growing_palette() -> Result<(), Box<dyn Error>> {
    let palette: Vec<u8> = (0..=u8::MAX).collect();
    let mut encoder = TCPNetworkEncoder::new(tokio::io::sink());
    encoder.set_compression((1, 6));

    // Both frames fit readily in a fresh encoder. The full palette needs
    // more output room than the smaller palette left in the reused buffer.
    for colors in [&palette[..128], &palette[..]] {
        let packet = CCustomPayload::new("test:palette", colors);
        let bytes = serialize_packet(&packet, &JavaMinecraftVersion::V_26_3)?;
        let mut frame = Vec::new();
        encoder.frame_packet(&bytes, &mut frame)?;

        let mut input = frame.as_slice();
        let frame_len = VarInt::decode(&mut input)?;
        assert_eq!(usize::try_from(frame_len.0)?, input.len());
        let data_len = VarInt::decode(&mut input)?;
        assert_eq!(usize::try_from(data_len.0)?, bytes.len());
        let mut decoded = Vec::new();
        let mut decoder = ZlibDecoder::new(input);
        decoder.read_to_end(&mut decoded)?;
        assert_eq!(decoded.as_slice(), bytes.as_ref());
        assert_eq!(decoder.total_in(), u64::try_from(input.len())?);
    }
    Ok(())
}
