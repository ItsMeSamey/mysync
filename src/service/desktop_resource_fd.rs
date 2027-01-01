//! Original reviewed Control source descriptor transfer. No path or
//! caller-selected identity enters this ancillary-data boundary.
use rustix::fs::{OFlags,fcntl_getfl};
use rustix::io::{FdFlags,fcntl_getfd};
use rustix::net::{RecvAncillaryBuffer,RecvAncillaryMessage,RecvFlags,ReturnFlags,recvmsg};
use std::{fs::File,io::{self,IoSliceMut,Read},mem::MaybeUninit,os::{fd::OwnedFd,unix::net::UnixStream}};

use centeral_sdk::control_file_exchange::SOURCE_FD_MARKER;
fn invalid()->io::Error{io::Error::new(io::ErrorKind::InvalidData,"Original Control source descriptor invalid")}

/// After the verified owner/review and exact declared offer were admitted,
/// the retained socket supplies exactly one CLOEXEC descriptor and marker.
/// The caller waits on the original pidfd/socket/deadline before this
/// nonblocking receive and requires the separate terminal EOF before effect.
pub(super) fn receive_one(socket:&UnixStream,expected_size:u64)->io::Result<File>{
    receive_one_inner(socket,expected_size,false)
}
/// Dedicated typed owned-body source only. Reuse the established ancillary
/// parser; stricter immutable owner descriptor policy must not change the
/// existing reviewed Control upload contract. The original verified mode12
/// socket, token/selector/current generation and EOF remain caller gates.
pub(super) fn receive_owned_source(socket:&UnixStream,expected_size:u64)->io::Result<File>{
    receive_one_inner(socket,expected_size,true)
}
fn receive_one_inner(socket:&UnixStream,expected_size:u64,require_readonly:bool)->io::Result<File>{
    let mut marker=[0u8;1];
    let mut iov=[IoSliceMut::new(&mut marker)];
    // Include extra descriptors to reject them explicitly. Any truncated
    // ancillary data is invalid, and the kernel closes undisclosed rights.
    let mut storage=[MaybeUninit::uninit();rustix::cmsg_space!(ScmRights(2))];
    let mut ancillary=RecvAncillaryBuffer::new(&mut storage);
    let received=recvmsg(socket,&mut iov,&mut ancillary,RecvFlags::CMSG_CLOEXEC|RecvFlags::DONTWAIT)?;
    let mut original:Option<OwnedFd>=None;
    let mut valid=received.bytes==1&&marker[0]==SOURCE_FD_MARKER
        && !received.flags.intersects(ReturnFlags::CTRUNC|ReturnFlags::TRUNC);
    for message in ancillary.drain(){
        match message{
            RecvAncillaryMessage::ScmRights(mut rights)=>{
                for fd in &mut rights{
                    if original.is_none(){original=Some(fd);}else{valid=false;drop(fd);}
                }
            },
            _=>valid=false,
        }
    }
    if !valid{return Err(invalid());}
    let fd=original.ok_or_else(invalid)?;
    if !fcntl_getfd(&fd)?.contains(FdFlags::CLOEXEC){return Err(invalid());}
    let flags=fcntl_getfl(&fd)?;
    let access=flags.intersection(OFlags::ACCMODE);
    if flags.contains(OFlags::PATH)||access==OFlags::WRONLY||(require_readonly&&access!=OFlags::RDONLY){return Err(invalid());}
    let file=File::from(fd);
    let meta=file.metadata()?;
    if !meta.is_file()||meta.len()!=expected_size{return Err(invalid());}
    Ok(file)
}
pub(super) fn require_eof(input:&mut impl Read)->io::Result<()>{
    let mut extra=[0u8;1];
    if input.read(&mut extra)?!=0{return Err(invalid());}
    Ok(())
}

#[cfg(test)]
mod tests{
    use super::*;
    use rustix::net::{SendAncillaryBuffer,SendAncillaryMessage,SendFlags,sendmsg};
    use std::{io::{IoSlice,Write},os::fd::AsFd};
    fn send(socket:&UnixStream,marker:u8,files:&[&File]){
        let fds=files.iter().map(|file|file.as_fd()).collect::<Vec<_>>();
        let mut storage=[MaybeUninit::uninit();rustix::cmsg_space!(ScmRights(3))];
        let mut ancillary=SendAncillaryBuffer::new(&mut storage);
        assert!(ancillary.push(SendAncillaryMessage::ScmRights(&fds)));
        assert_eq!(sendmsg(socket,&[IoSlice::new(&[marker])],&mut ancillary,SendFlags::empty()).unwrap(),1);
    }
    #[test]
    fn exact_regular_readable_cloexec_and_terminal_eof(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("owned.bin");
        File::create(&path).unwrap().write_all(b"owned").unwrap();
        let source=File::open(&path).unwrap();
        let (client,mut server)=UnixStream::pair().unwrap();
        send(&client,SOURCE_FD_MARKER,&[&source]);
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut received=receive_one(&server,5).unwrap();
        require_eof(&mut server).unwrap();
        let mut bytes=Vec::new();received.read_to_end(&mut bytes).unwrap();assert_eq!(bytes,b"owned");
        assert!(fcntl_getfd(&received).unwrap().contains(FdFlags::CLOEXEC));
    }
    #[test]
    fn owned_body_strict_readonly_does_not_change_control_readwrite(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("opaque");
        File::create(&path).unwrap().write_all(b"cipher").unwrap();
        let rw=std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let ro=File::open(&path).unwrap();
        let (client,server)=UnixStream::pair().unwrap();send(&client,SOURCE_FD_MARKER,&[&rw]);
        assert!(receive_one(&server,6).is_ok());
        let (client,server)=UnixStream::pair().unwrap();send(&client,SOURCE_FD_MARKER,&[&rw]);
        assert!(receive_owned_source(&server,6).is_err());
        let (client,mut server)=UnixStream::pair().unwrap();send(&client,SOURCE_FD_MARKER,&[&ro]);
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut f=receive_owned_source(&server,6).unwrap();require_eof(&mut server).unwrap();
        let mut bytes=Vec::new();f.read_to_end(&mut bytes).unwrap();assert_eq!(bytes,b"cipher");
        let (client,server)=UnixStream::pair().unwrap();send(&client,SOURCE_FD_MARKER,&[&ro,&ro]);
        assert!(receive_owned_source(&server,6).is_err());
    }
    #[test]
    fn rejects_wrong_marker_size_multiple_truncated_and_nonregular(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("owned.bin");
        File::create(&path).unwrap().write_all(b"owned").unwrap();
        let source=File::open(&path).unwrap();let directory=File::open(dir.path()).unwrap();
        let writeonly=std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let path_only=File::from(rustix::fs::open(&path,OFlags::PATH|OFlags::CLOEXEC,rustix::fs::Mode::empty()).unwrap());
        let fd_count=||std::fs::read_dir("/proc/self/fd").unwrap().count();
        let before=fd_count();
        for (marker,size,files) in [
            (0,5,vec![&source]),
            (SOURCE_FD_MARKER,6,vec![&source]),
            (SOURCE_FD_MARKER,5,vec![&source,&source]),
            (SOURCE_FD_MARKER,5,vec![&source,&source,&source]),
            (SOURCE_FD_MARKER,0,vec![&directory]),
            (SOURCE_FD_MARKER,5,vec![&writeonly]),
            (SOURCE_FD_MARKER,5,vec![&path_only]),
        ]{
            let (client,server)=UnixStream::pair().unwrap();send(&client,marker,&files);
            assert!(receive_one(&server,size).is_err());
        }
        assert_eq!(fd_count(),before);
        let (mut client,mut server)=UnixStream::pair().unwrap();client.write_all(b"F").unwrap();
        assert!(receive_one(&server,5).is_err());
        send(&client,SOURCE_FD_MARKER,&[&source]);client.write_all(b"x").unwrap();
        let _owned=receive_one(&server,5).unwrap();assert!(require_eof(&mut server).is_err());
    }
}
