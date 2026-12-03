use std::io::{Read, Write, BufWriter};
use std::fs::File;
use std::net::TcpStream;

mod filedata;

const SYNCFILE: &str = "./client/data.test";
const CHUNK_SIZE: usize = 4096;

fn main() -> std::io::Result<()> {
    let mut stream = TcpStream::connect("127.0.0.1:7878")?;

    let file_data = filedata::get_file_metadata(SYNCFILE);

    if file_data.is_err() {
        println!("Failed to get file metadata");
        println!("Error: {:?}", file_data.err());
        return Ok(());
    }

    let file_data = file_data.unwrap();
    println!("{:?}", file_data);

    // 4. Send the JSON back to the client
    if stream.write_all(filedata::serialize(&file_data).unwrap().as_bytes()).is_err() {
        println!("Failed to send file metadata to server");
        return Ok(());
    }

    let mut buffer = [0; 1];
    let _ = stream.read(&mut buffer)?;
    println!("Received: {:?}", buffer[0]);

    if buffer[0] == 0 {
        println!("Server will send the file");

        // Get the number of chunks from the server
        let mut count_bytes = [0u8; 8];
        stream.read_exact(&mut count_bytes)?;
        let num_chunks = u64::from_be_bytes(count_bytes);

        let mut size_bytes = [0u8; 8];
        stream.read_exact(&mut size_bytes)?;
        let file_size = u64::from_be_bytes(size_bytes);

        println!("Num Chunks: {}", num_chunks);
        println!("File Size: {}", file_size);

        let out_file = File::create("./client/data.test")?;
        let mut writer = BufWriter::new(out_file);
        let mut remaining = file_size;
        let mut buf = vec![0u8; CHUNK_SIZE];

        for _chunk_idx in 0..num_chunks {
            let to_read = remaining.min(CHUNK_SIZE as u64) as usize;
            stream.read_exact(&mut buf[..to_read])?;
            writer.write_all(&buf[..to_read])?;
            remaining -= to_read as u64;
        }

        writer.flush()?;
        println!("Received {file_size} bytes across {num_chunks} chunks into ./client/data.test");
    } else if buffer[0] == 1 {
        println!("Server is ready to receive the file");
    } else {
        println!("Unknown response from server");
    }

    Ok(())
}
