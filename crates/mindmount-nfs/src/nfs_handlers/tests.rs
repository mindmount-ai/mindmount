//! The handlers driven with XDR-encoded arguments, as a client sends them, over a fake file
//! system that records what reaches it.

use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use super::*;
use crate::nfs::*;
use crate::transaction_tracker::TransactionTracker;
use crate::vfs::{CreateHow, DirEntry, NFSFileSystem, ReadDirResult};

const ROOT: fileid3 = 1;
const ENTRY_COUNT: usize = 2_500;
/// Entry ids start here so that a handler sending file ids as cookies is caught.
const FIRST_ENTRY_ID: fileid3 = 1_000;
const FAKE_VERIFIER: cookieverf3 = *b"snapshot";
const XID: u32 = 7;
/// Small enough that every reply is cut short of what the file system returned.
const READDIR_COUNT: u32 = 1_024;
const READDIRPLUS_DIRCOUNT: u32 = 1_024;
const READDIRPLUS_MAXCOUNT: u32 = 4_096;
const LISTING_CALL_LIMIT: usize = 10_000;

/// A folder of `ENTRY_COUNT` files whose cookie is the entry's position plus one.
#[derive(Default)]
pub(crate) struct FakeFs {
    verifiers_received: Mutex<Vec<cookieverf3>>,
    creates: Mutex<Vec<CreateHow>>,
    setattrs: Mutex<usize>,
}

fn entry_name(index: usize) -> String {
    format!("file-{index:04}")
}

fn entry_id(index: usize) -> fileid3 {
    FIRST_ENTRY_ID + fileid3::try_from(index).unwrap()
}

#[async_trait]
impl NFSFileSystem for FakeFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT
    }

    /// Every name exists, so a handler that looks a name up itself before a create is caught.
    async fn lookup(&self, _dirid: fileid3, _filename: &filename3) -> Result<fileid3, nfsstat3> {
        Ok(entry_id(0))
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        Ok(fattr3 {
            fileid: id,
            ..fattr3::default()
        })
    }

    async fn setattr(&self, _id: fileid3, _setattr: sattr3) -> Result<fattr3, nfsstat3> {
        *self.setattrs.lock().unwrap() += 1;
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn read(&self, _id: fileid3, _offset: u64, _count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn write(&self, _id: fileid3, _offset: u64, _data: &[u8]) -> Result<fattr3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn create(
        &self,
        _dirid: fileid3,
        _filename: &filename3,
        how: CreateHow,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        self.creates.lock().unwrap().push(how);
        let id = entry_id(ENTRY_COUNT);
        Ok((id, self.getattr(id).await?))
    }

    async fn mkdir(&self, _dirid: fileid3, _dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn remove(&self, _dirid: fileid3, _filename: &filename3) -> Result<(), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn rename(
        &self,
        _from_dirid: fileid3,
        _from_filename: &filename3,
        _to_dirid: fileid3,
        _to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readdir(
        &self,
        _dirid: fileid3,
        cookie: u64,
        verifier: cookieverf3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        self.verifiers_received.lock().unwrap().push(verifier);
        let start = usize::try_from(cookie).unwrap();
        let stop = (start + max_entries).min(ENTRY_COUNT);
        let mut entries = Vec::new();
        for index in start..stop {
            entries.push(DirEntry {
                fileid: entry_id(index),
                name: entry_name(index).into_bytes().into(),
                attr: self.getattr(entry_id(index)).await?,
                cookie: u64::try_from(index + 1).unwrap(),
            });
        }
        Ok(ReadDirResult {
            entries,
            end: stop == ENTRY_COUNT,
            verifier: FAKE_VERIFIER,
        })
    }

    async fn symlink(
        &self,
        _dirid: fileid3,
        _linkname: &filename3,
        _symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}

fn context_over(fs: &Arc<FakeFs>) -> RPCContext {
    RPCContext {
        local_port: 0,
        client_addr: "test".to_string(),
        auth: crate::rpc::auth_unix::default(),
        vfs: fs.clone(),
        mount_signal: None,
        export_name: Arc::new("/".to_string()),
        transaction_tracker: Arc::new(TransactionTracker::new(Duration::from_secs(60))),
    }
}

fn encode(args: &impl XDR) -> Vec<u8> {
    let mut bytes = Vec::new();
    args.serialize(&mut bytes).unwrap();
    bytes
}

/// The reply with its RPC header checked and skipped.
fn reply_body(reply: Vec<u8>) -> Cursor<Vec<u8>> {
    let header = encode(&make_success_reply(XID));
    assert_eq!(reply[..header.len()], header[..], "an accepted RPC reply");
    let mut body = Cursor::new(reply);
    body.set_position(u64::try_from(header.len()).unwrap());
    body
}

fn decode<T: XDR + Default>(body: &mut impl Read) -> T {
    let mut value = T::default();
    value.deserialize(body).unwrap();
    value
}

fn status_of(body: &mut impl Read) -> u32 {
    decode::<u32>(body)
}

struct ListingPage {
    names: Vec<String>,
    last_cookie: Option<cookie3>,
    verifier: cookieverf3,
    eof: bool,
}

async fn readdir_page(context: &RPCContext, cookie: cookie3, verifier: cookieverf3) -> ListingPage {
    let args = READDIR3args {
        dir: context.vfs.id_to_fh(ROOT),
        cookie,
        cookieverf: verifier,
        dircount: READDIR_COUNT,
    };
    let mut reply = Vec::new();
    nfsproc3_readdir(XID, &mut Cursor::new(encode(&args)), &mut reply, context)
        .await
        .unwrap();
    let mut body = reply_body(reply);
    assert_eq!(status_of(&mut body), nfsstat3::NFS3_OK as u32);
    decode::<post_op_attr>(&mut body);
    let verifier = decode::<cookieverf3>(&mut body);
    let mut page = ListingPage {
        names: Vec::new(),
        last_cookie: None,
        verifier,
        eof: false,
    };
    while decode::<bool>(&mut body) {
        let entry = decode::<entry3>(&mut body);
        page.names.push(String::from_utf8(entry.name.0).unwrap());
        page.last_cookie = Some(entry.cookie);
    }
    page.eof = decode::<bool>(&mut body);
    page
}

async fn readdirplus_page(context: &RPCContext, cookie: cookie3, verifier: cookieverf3) -> ListingPage {
    let args = READDIRPLUS3args {
        dir: context.vfs.id_to_fh(ROOT),
        cookie,
        cookieverf: verifier,
        dircount: READDIRPLUS_DIRCOUNT,
        maxcount: READDIRPLUS_MAXCOUNT,
    };
    let mut reply = Vec::new();
    nfsproc3_readdirplus(XID, &mut Cursor::new(encode(&args)), &mut reply, context)
        .await
        .unwrap();
    let mut body = reply_body(reply);
    assert_eq!(status_of(&mut body), nfsstat3::NFS3_OK as u32);
    decode::<post_op_attr>(&mut body);
    let verifier = decode::<cookieverf3>(&mut body);
    let mut page = ListingPage {
        names: Vec::new(),
        last_cookie: None,
        verifier,
        eof: false,
    };
    while decode::<bool>(&mut body) {
        let entry = decode::<entryplus3>(&mut body);
        page.names.push(String::from_utf8(entry.name.0).unwrap());
        page.last_cookie = Some(entry.cookie);
    }
    page.eof = decode::<bool>(&mut body);
    page
}

/// Pages a whole listing as a client does: each call resumes at the last entry's cookie with
/// the verifier of the reply before.
async fn list_all<F, Fut>(page_at: F) -> Vec<String>
where
    F: Fn(cookie3, cookieverf3) -> Fut,
    Fut: Future<Output = ListingPage>,
{
    let mut names = Vec::new();
    let mut cookie = 0;
    let mut verifier = cookieverf3::default();
    for _ in 0..LISTING_CALL_LIMIT {
        let page = page_at(cookie, verifier).await;
        assert!(!page.names.is_empty(), "a reply with no entries at cookie {cookie}");
        names.extend(page.names);
        if page.eof {
            assert_eq!(names.len(), ENTRY_COUNT, "eof before the last entry");
            return names;
        }
        cookie = page.last_cookie.unwrap();
        verifier = page.verifier;
        assert!(names.len() < ENTRY_COUNT, "no eof on the reply with the last entry");
    }
    panic!("the listing did not end within {LISTING_CALL_LIMIT} calls");
}

fn all_names() -> Vec<String> {
    (0..ENTRY_COUNT).map(entry_name).collect()
}

#[tokio::test]
async fn readdir_pages_by_entry_cookie_until_end() {
    let fs = Arc::new(FakeFs::default());
    let context = context_over(&fs);

    let listed = list_all(|cookie, verifier| readdir_page(&context, cookie, verifier)).await;
    assert_eq!(listed, all_names());

    let listed_plus = list_all(|cookie, verifier| readdirplus_page(&context, cookie, verifier)).await;
    assert_eq!(listed_plus, all_names());
}

#[tokio::test]
async fn readdirplus_sends_the_file_systems_verifier() {
    let fs = Arc::new(FakeFs::default());
    let context = context_over(&fs);

    let first = readdirplus_page(&context, 0, cookieverf3::default()).await;
    assert_eq!(first.verifier, FAKE_VERIFIER);
    let first_plain = readdir_page(&context, 0, cookieverf3::default()).await;
    assert_eq!(first_plain.verifier, FAKE_VERIFIER);

    // A verifier the file system never gave is passed on, not refused by the handler.
    let unknown: cookieverf3 = *b"unknown!";
    let next = readdirplus_page(&context, first.last_cookie.unwrap(), unknown).await;
    assert!(!next.names.is_empty());
    assert_eq!(
        *fs.verifiers_received.lock().unwrap(),
        vec![cookieverf3::default(), cookieverf3::default(), unknown]
    );
}

fn create_args(name: &str, how: &dyn Fn(&mut Vec<u8>)) -> Vec<u8> {
    let fs_handle = FakeFs::default().id_to_fh(ROOT);
    let mut bytes = encode(&diropargs3 {
        dir: fs_handle,
        name: name.as_bytes().into(),
    });
    how(&mut bytes);
    bytes
}

async fn create(context: &RPCContext, args: Vec<u8>) -> u32 {
    let mut reply = Vec::new();
    nfsproc3_create(XID, &mut Cursor::new(args), &mut reply, context).await.unwrap();
    status_of(&mut reply_body(reply))
}

#[tokio::test]
async fn create_passes_the_mode_to_the_file_system() {
    const MODE: mode3 = 0o640;
    let fs = Arc::new(FakeFs::default());
    let context = context_over(&fs);
    let attributes = sattr3 {
        mode: set_mode3::mode(MODE),
        ..sattr3::default()
    };

    let unchecked = create_args("unchecked", &|bytes| {
        createmode3::UNCHECKED.serialize(bytes).unwrap();
        attributes.serialize(bytes).unwrap();
    });
    let guarded = create_args("guarded", &|bytes| {
        createmode3::GUARDED.serialize(bytes).unwrap();
        attributes.serialize(bytes).unwrap();
    });
    let exclusive = create_args("exclusive", &|bytes| {
        createmode3::EXCLUSIVE.serialize(bytes).unwrap();
        createverf3::default().serialize(bytes).unwrap();
    });
    for args in [unchecked, guarded, exclusive] {
        assert_eq!(create(&context, args).await, nfsstat3::NFS3_OK as u32);
    }

    let creates = fs.creates.lock().unwrap();
    assert_eq!(creates.len(), 3, "every mode reaches the file system: {creates:?}");
    assert!(
        matches!(
            creates[0],
            CreateHow::Unchecked(sattr3 {
                mode: set_mode3::mode(MODE),
                ..
            })
        ),
        "{:?}",
        creates[0]
    );
    assert!(
        matches!(
            creates[1],
            CreateHow::Guarded(sattr3 {
                mode: set_mode3::mode(MODE),
                ..
            })
        ),
        "{:?}",
        creates[1]
    );
    assert!(matches!(creates[2], CreateHow::Exclusive), "{:?}", creates[2]);
}

async fn call(context: &RPCContext, procedure: NFSProgram) -> Vec<u8> {
    let call = call_body {
        rpcvers: 2,
        prog: PROGRAM,
        vers: VERSION,
        proc: procedure as u32,
        ..call_body::default()
    };
    let mut reply = Vec::new();
    handle_nfs(XID, call, &mut Cursor::new(Vec::new()), &mut reply, context)
        .await
        .unwrap();
    reply
}

#[tokio::test]
async fn link_and_mknod_answer_perm() {
    let fs = Arc::new(FakeFs::default());
    let context = context_over(&fs);
    let empty_wcc = encode(&wcc_data::default());

    let mut link = reply_body(call(&context, NFSProgram::NFSPROC3_LINK).await);
    assert_eq!(status_of(&mut link), nfsstat3::NFS3ERR_PERM as u32);
    let mut link_rest = Vec::new();
    link.read_to_end(&mut link_rest).unwrap();
    let mut expected_link_rest = encode(&post_op_attr::Void);
    expected_link_rest.extend(&empty_wcc);
    assert_eq!(link_rest, expected_link_rest, "empty file attributes and folder wcc data");

    let mut mknod = reply_body(call(&context, NFSProgram::NFSPROC3_MKNOD).await);
    assert_eq!(status_of(&mut mknod), nfsstat3::NFS3ERR_PERM as u32);
    let mut mknod_rest = Vec::new();
    mknod.read_to_end(&mut mknod_rest).unwrap();
    assert_eq!(mknod_rest, empty_wcc, "empty folder wcc data");
}

/// A guarded SETATTR whose ctime differs from the file's gets one `NOT_SYNC` reply and
/// changes nothing; the handler used to go on, call `setattr` and write a second reply.
#[tokio::test]
async fn setattr_with_a_stale_guard_answers_not_sync_once() {
    let fs = Arc::new(FakeFs::default());
    let context = context_over(&fs);
    let args = encode(&SETATTR3args {
        object: fs.id_to_fh(ROOT),
        new_attribute: sattr3::default(),
        guard: sattrguard3::obj_ctime(nfstime3 {
            seconds: 5,
            nseconds: 0,
        }),
    });

    let mut reply = Vec::new();
    nfsproc3_setattr(XID, &mut Cursor::new(args), &mut reply, &context)
        .await
        .unwrap();
    let mut body = reply_body(reply);
    assert_eq!(status_of(&mut body), nfsstat3::NFS3ERR_NOT_SYNC as u32);
    let mut rest = Vec::new();
    body.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, encode(&wcc_data::default()), "empty wcc data and nothing after it");
    assert_eq!(*fs.setattrs.lock().unwrap(), 0, "the file system was not asked");
}
