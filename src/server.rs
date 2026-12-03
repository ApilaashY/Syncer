mod filedata;

use std::io::{Read, Write, BufReader};
use std::net::{TcpListener};
use std::fs::File;

const SYNCFILE: &str = "./server/data.test";
const CHUNK_SIZE: usize = 4096;

fn send_server(mut stream: std::net::TcpStream) {
    // Implement the logic to send the file to the client

    // Tell client that server will send
    let _ = stream.write_all(&[0]);

    // Get the file data
    let file = File::open(SYNCFILE).unwrap();
    let file_size = file.metadata().unwrap().len();

    // Ceiling division: number of 4096-byte chunks needed
    let chunk_size_u64 = CHUNK_SIZE as u64;
    let num_chunks: u64 = file_size.div_ceil(chunk_size_u64);
    println!("Num Chunks: {}", num_chunks);
    println!("File Size: {}", file_size);
    let _ = stream.write_all(&num_chunks.to_be_bytes());
    let _ = stream.write_all(&file_size.to_be_bytes());

    // 2. Stream the file in 4096-byte chunks
    let mut reader = BufReader::new(file);
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut sent_chunks: u64 = 0;

    loop {
        let n = reader.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        // Send only the bytes actually read (final chunk may be smaller than 4096)
        stream.write_all(&buf[..n]).unwrap();
        sent_chunks += 1;
    }

    stream.flush().unwrap();
    debug_assert_eq!(sent_chunks, num_chunks);
    println!("Sent {file_size} bytes in {sent_chunks} chunks.");
}

fn receive_server(mut stream: std::net::TcpStream) {
    // Implement the logic to receive the file from the client

    // Tell client that server is ready to receive
    let _ = stream.write_all(&[1]);
}

fn main() -> std::io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:7878")?;
    println!("Server listening on 127.0.0.1:7878");

    for stream in listener.incoming() {
        if let Ok(mut stream) = stream {
            // Get file data to send
            let file_data = filedata::get_file_metadata(SYNCFILE);

            if file_data.is_err() {
                println!("Failed to get file metadata");
                println!("Error: {:?}", file_data.err());
                break;
            }

            let file_data = file_data.unwrap();
            println!("{:?}", file_data);

            // // 4. Send the JSON back to the client
            // if stream.write_all(filedata::serialize(&file_data).unwrap().as_bytes()).is_err() {
            //     break;
            // }

            let mut buffer = [0; 512];
            let bytes_read = stream.read(&mut buffer)?;
            let received_data = filedata::deserialize(&String::from_utf8_lossy(&buffer[..bytes_read])).unwrap();
            println!("Received: {:?}", received_data);



            // Compare the file metadata and see who should send
            let mut server_send = true;

            // First check if files exist on both
            if file_data.hash == "0" {
                server_send = false;
            }
            if received_data.hash == "0" {
                server_send = true;
            }

            // Check if we even need to send by seeing if the hashes are the same
            let should_transfer = received_data.hash != file_data.hash;

            if !should_transfer {
                continue;
            }

            // Check which copy is newer based on modified time
            if file_data.modified_time > received_data.modified_time {
                server_send = true;
            } else {
                server_send = false;
            }
            
            if server_send {
                println!("Server will send the file");
                send_server(stream);
            } else {
                println!("Server will receive the file");
                receive_server(stream);
            }

        }
    }
    Ok(())
}
