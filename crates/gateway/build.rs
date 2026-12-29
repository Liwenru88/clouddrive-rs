fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 使用内嵌 protoc 二进制，确保无系统 protoc 的开发机也可稳定编译 proto/vfs.proto
    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    std::env::set_var("PROTOC", protoc);

    println!("cargo:rerun-if-changed=../../proto/vfs.proto");
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&["../../proto/vfs.proto"], &["../../proto"])?;
    Ok(())
}
