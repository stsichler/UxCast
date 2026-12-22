//! Browsing with Windows' own DNS-SD service. With a client of our own, the
//! firewall would ask the user for permission.

use std::collections::HashMap;
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr::{null_mut, slice_from_raw_parts};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use windows_sys::Win32::Foundation::DNS_REQUEST_PENDING;
use windows_sys::Win32::NetworkManagement::Dns::{
    DNS_QUERY_REQUEST_VERSION1, DNS_RECORDW, DNS_SERVICE_BROWSE_REQUEST,
    DNS_SERVICE_BROWSE_REQUEST_0, DNS_SERVICE_CANCEL, DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_PTR,
    DNS_TYPE_SRV, DNS_TYPE_TEXT, DnsFree, DnsFreeRecordList, DnsServiceBrowse,
    DnsServiceBrowseCancel,
};

use super::{AIRPLAY_SERVICE, RAOP_SERVICE, Service};

/// What a running query reports to.
struct Query {
    kind: &'static str,
    found: Sender<Service>,
}

/// A running query; cancelled on drop.
struct Running(Box<DNS_SERVICE_CANCEL>);

impl Drop for Running {
    fn drop(&mut self) {
        unsafe { DnsServiceBrowseCancel(&*self.0) };
    }
}

/// Report services to `found` until it returns true, at most for `timeout`.
pub fn browse(timeout: Duration, mut found: impl FnMut(Service) -> bool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let (tx, services) = channel();
    let _running = [
        start(AIRPLAY_SERVICE, tx.clone())?,
        start(RAOP_SERVICE, tx)?,
    ];
    let left = || deadline.saturating_duration_since(Instant::now());
    while let Ok(service) = services.recv_timeout(left()) {
        if found(service) {
            break;
        }
    }
    Ok(())
}

fn start(kind: &'static str, found: Sender<Service>) -> Result<Running> {
    let name: Vec<u16> = kind.trim_end_matches('.').encode_utf16().collect();
    let name = [name, vec![0]].concat();
    // Never freed: a last report may come even after cancelling
    let query: &'static Query = Box::leak(Box::new(Query { kind, found }));
    let request = DNS_SERVICE_BROWSE_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1,
        InterfaceIndex: 0, // all
        QueryName: name.as_ptr(),
        Anonymous: DNS_SERVICE_BROWSE_REQUEST_0 {
            pBrowseCallback: Some(on_records),
        },
        pQueryContext: query as *const Query as *mut c_void,
    };
    let mut cancel = Box::new(DNS_SERVICE_CANCEL {
        reserved: null_mut(),
    });
    let status = unsafe { DnsServiceBrowse(&request, &mut *cancel) };
    if status != DNS_REQUEST_PENDING {
        bail!("cannot search for receivers: Windows error {status}");
    }
    Ok(Running(cancel))
}

unsafe extern "system" fn on_records(
    _status: u32,
    context: *const c_void,
    records: *const DNS_RECORDW,
) {
    let query = unsafe { &*(context as *const Query) };
    if let Some(service) = unsafe { service(query.kind, records) } {
        let _ = query.found.send(service);
    }
    unsafe { DnsFree(records as *const c_void, DnsFreeRecordList) };
}

/// The service that a list of records describes.
unsafe fn service(kind: &'static str, records: *const DNS_RECORDW) -> Option<Service> {
    let mut service = Service {
        kind,
        instance: String::new(),
        host: String::new(),
        port: 0,
        addresses: Vec::new(),
        txt: HashMap::new(),
    };
    let mut next = records;
    while let Some(record) = unsafe { next.as_ref() } {
        next = record.pNext;
        if record.dwTtl == 0 {
            continue; // the receiver says goodbye
        }
        let data = &record.Data;
        match record.wType {
            DNS_TYPE_PTR => {
                let name = unsafe { text(data.PTR.pNameHost) };
                let name = name.strip_suffix(kind.trim_end_matches('.'))?;
                service.instance = name.strip_suffix('.')?.to_string();
            }
            DNS_TYPE_SRV => {
                service.host = unsafe { text(data.SRV.pNameTarget) } + ".";
                service.port = unsafe { data.SRV.wPort };
            }
            DNS_TYPE_TEXT => {
                let count = unsafe { data.TXT.dwStringCount } as usize;
                let first = unsafe { &raw const data.TXT.pStringArray }.cast::<*mut u16>();
                for i in 0..count {
                    let entry = unsafe { text(*first.add(i)) };
                    let (key, value) = entry.split_once('=').unwrap_or((&entry, ""));
                    service.txt.insert(key.to_string(), value.to_string());
                }
            }
            DNS_TYPE_A => {
                let ip = unsafe { data.A.IpAddress }.to_ne_bytes();
                service.addresses.push(Ipv4Addr::from(ip).into());
            }
            DNS_TYPE_AAAA => {
                let ip = unsafe { data.AAAA.Ip6Address.IP6Byte };
                service.addresses.push(IpAddr::V6(Ipv6Addr::from(ip)));
            }
            _ => {}
        }
    }
    (!service.instance.is_empty() && service.port != 0).then_some(service)
}

/// A string that ends with 0.
unsafe fn text(s: *const u16) -> String {
    if s.is_null() {
        return String::new();
    }
    let len = (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count();
    String::from_utf16_lossy(unsafe { &*slice_from_raw_parts(s, len) })
}
