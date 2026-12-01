//! `READ_BUFFER_CAPACITY` must cover every header probe of volo-thrift's built-in codecs, or the
//! codec could not detect the protocol from the first fill of a shmipc read buffer.

#[test]
fn read_buffer_capacity_covers_builtin_codec_probes() {
    let max_probe = [
        volo_thrift::codec::default::thrift::HEADER_DETECT_LENGTH,
        volo_thrift::codec::default::framed::HEADER_DETECT_LENGTH,
        volo_thrift::codec::default::ttheader::HEADER_DETECT_LENGTH,
    ]
    .into_iter()
    .max()
    .unwrap();
    assert!(max_probe <= volo_shmipc::READ_BUFFER_CAPACITY);
}
