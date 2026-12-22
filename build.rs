fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Protobuf code generation (and its `protoc` requirement) belongs to the
    // `server` feature. The runtime core has no generated code.
    #[cfg(feature = "server")]
    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&["proto/classify.proto", "proto/health.proto"], &["proto"])?;
    Ok(())
}
