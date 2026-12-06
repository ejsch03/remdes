//! UPnP's Internet Gateway Device: the router is found by multicast (SSDP), tells in XML where
//! to ask it things, and is asked to forward a port by SOAP, over HTTP.

use super::{LIFETIME, NoAnswer, local_toward};
use anyhow::{Context, Result, anyhow, bail, ensure};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    fmt,
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket},
    time::{Duration, Instant},
};

/// Where devices hear searches.
const SSDP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);

/// What's searched for: routers, of either version.
const ROUTERS: [&str; 2] = [
    "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
];

/// The services that forward ports, the best first.
const SERVICES: [&str; 3] = [
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];

/// How long routers have to answer a search. (They're told a second.)
const SEARCH: Duration = Duration::from_millis(1500);

/// How long each step of an HTTP request may take.
const HTTP_TIMEOUT: Duration = Duration::from_secs(3);

/// The longest answer that's read.
const MOST: usize = 256 * 1024;

/// How many other ports are tried when another computer has the port.
const OTHER_PORTS: u16 = 8;

/// The router's error: another computer has the port.
const CONFLICT: u16 = 718;

/// The router's error: it only forwards until told to stop.
const ONLY_PERMANENT: u16 = 725;

/// A port a router forwards.
pub struct Mapping {
    control: Url,
    service: &'static str,
    internal: SocketAddrV4,
    pub external: SocketAddrV4,
    /// Seconds it lasts; 0 until it's deleted.
    lease: u32,
}

impl Mapping {
    /// Asks the router, which is `gateway` if that's known, to forward `port` for `lifetime`;
    /// returns for how long it will.
    pub fn new(
        gateway: Option<Ipv4Addr>,
        port: u16,
        lifetime: Duration,
    ) -> Result<(Self, Duration)> {
        let location = search(gateway)?;
        Self::at(&location, port, lifetime).map_err(asked)
    }

    /// Asks the router that describes itself at `location`.
    fn at(location: &Url, port: u16, lifetime: Duration) -> Result<(Self, Duration)> {
        let (status, description) = http(location.host, &get(location))?;
        ensure!(status == 200, "it doesn't describe itself: HTTP {status}");
        let description = String::from_utf8_lossy(&description);
        let (control, service) =
            control(&description, location).context("it has no service that forwards ports")?;
        let mut mapping = Self {
            internal: SocketAddrV4::new(local_toward(control.host)?, port),
            control,
            service,
            // The same port, if it can be.
            external: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port),
            lease: u32::try_from(lifetime.as_secs()).unwrap_or(u32::MAX),
        };
        let mut other = 0;
        loop {
            match mapping.add() {
                std::result::Result::Ok(()) => break,
                // Another computer has it: the next one, then.
                Err(e) if fault(&e) == Some(CONFLICT) && other < OTHER_PORTS => {
                    other += 1;
                    let Some(next) = port.checked_add(other) else {
                        return Err(e);
                    };
                    mapping.external.set_port(next);
                }
                Err(e) => return Err(e),
            }
        }
        let lifetime = mapping.find_address()?;
        Ok((mapping, lifetime))
    }

    /// Asks for it again; returns for how long the router will forward.
    pub fn renew(&mut self) -> Result<Duration> {
        self.add().map_err(asked)?;
        self.find_address().map_err(asked)
    }

    pub fn delete(&mut self) {
        let external = self.external.port().to_string();
        let arguments = [
            ("NewRemoteHost", ""),
            ("NewExternalPort", &external),
            ("NewProtocol", "UDP"),
        ];
        let _ = soap(&self.control, self.service, "DeletePortMapping", &arguments);
    }

    /// Asks the router to forward the port, as long as it lets it.
    fn add(&mut self) -> Result<()> {
        match self.add_for(self.lease) {
            Err(e) if fault(&e) == Some(ONLY_PERMANENT) && self.lease != 0 => {
                self.lease = 0;
                self.add_for(0)
            }
            result => result,
        }
    }

    fn add_for(&self, lease: u32) -> Result<()> {
        let external = self.external.port().to_string();
        let internal = self.internal.port().to_string();
        let client = self.internal.ip().to_string();
        let lease = lease.to_string();
        let arguments = [
            ("NewRemoteHost", ""),
            ("NewExternalPort", &external),
            ("NewProtocol", "UDP"),
            ("NewInternalPort", &internal),
            ("NewInternalClient", &client),
            ("NewEnabled", "1"),
            ("NewPortMappingDescription", "remdes"),
            ("NewLeaseDuration", &lease),
        ];
        soap(&self.control, self.service, "AddPortMapping", &arguments).map(drop)
    }

    /// Learns the public address; returns for how long the port's forwarded.
    fn find_address(&mut self) -> Result<Duration> {
        let answer = soap(&self.control, self.service, "GetExternalIPAddress", &[])?;
        let ip = element(&answer, "NewExternalIPAddress")
            .and_then(|ip| ip.trim().parse::<Ipv4Addr>().ok())
            .filter(|ip| !ip.is_unspecified())
            .context("it has no public address: is it connected to the internet?")?;
        self.external.set_ip(ip);
        Ok(match self.lease {
            0 => LIFETIME,
            lease => Duration::from_secs(lease.into()),
        })
    }
}

/// What went wrong, as the router was asked by UPnP.
fn asked(error: anyhow::Error) -> anyhow::Error {
    anyhow!("asked by UPnP, {error:#}")
}

/// An `http://` URL of a numeric IPv4 address.
#[derive(Clone, Debug, PartialEq)]
struct Url {
    host: SocketAddrV4,
    path: String,
}

impl Url {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let scheme = text.get(..7)?;
        if !scheme.eq_ignore_ascii_case("http://") {
            return None;
        }
        let rest = &text[7..];
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, "/"),
        };
        let (ip, port) = match authority.split_once(':') {
            Some((ip, port)) => (ip, port.parse().ok()?),
            None => (authority, 80),
        };
        let host = SocketAddrV4::new(ip.parse().ok()?, port);
        Some(Self {
            host,
            path: path.to_owned(),
        })
    }

    /// Where `reference` leads from here.
    fn join(&self, reference: &str) -> Option<Self> {
        let reference = reference.trim();
        if reference
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        {
            return Self::parse(reference);
        }
        let path = match reference.starts_with('/') {
            true => reference.to_owned(),
            false => {
                let folder = self.path.rfind('/').map_or("/", |i| &self.path[..=i]);
                format!("{folder}{reference}")
            }
        };
        Some(Self {
            host: self.host,
            path,
        })
    }
}

/// Finds the router by multicast; returns where it describes itself. It's `gateway` if that's
/// known: other devices may answer too.
fn search(gateway: Option<Ipv4Addr>) -> Result<Url> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)).into())?;
    let direct = gateway.map(|gateway| SocketAddrV4::new(gateway, SSDP.port()));
    if let Some(direct) = direct
        && let std::result::Result::Ok(local) = local_toward(direct)
    {
        // Out the way to it.
        socket.set_multicast_if_v4(&local)?;
    }
    socket.set_multicast_ttl_v4(2)?;
    let socket = UdpSocket::from(socket);
    // (Asked directly too, where multicast doesn't get through.)
    for to in std::iter::once(SSDP).chain(direct) {
        for router in ROUTERS {
            socket.send_to(search_request(to, router).as_bytes(), to)?;
        }
    }
    let until = Instant::now() + SEARCH;
    let mut buf = [0; 2048];
    while let Some(left) = (until.checked_duration_since(Instant::now())).filter(|t| !t.is_zero()) {
        socket.set_read_timeout(Some(left))?;
        let (len, from) = match socket.recv_from(&mut buf) {
            std::result::Result::Ok((len, SocketAddr::V4(from))) => (len, from),
            std::result::Result::Ok(_) => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            // Nothing heard the direct one.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        // Only a device describing itself is asked.
        let location = location(&buf[..len]).filter(|location| location.host.ip() == from.ip());
        if let Some(location) = location
            && gateway.is_none_or(|gateway| gateway == *from.ip())
        {
            return Ok(location);
        }
    }
    Err(NoAnswer.into())
}

fn search_request(to: SocketAddrV4, router: &str) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {to}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {router}\r\n\r\n"
    )
}

/// Where a device that answered a search describes itself.
fn location(answer: &[u8]) -> Option<Url> {
    let answer = std::str::from_utf8(answer).ok()?;
    let mut lines = answer.lines();
    let status = lines.next()?;
    if !status.starts_with("HTTP/1.") || status.split_whitespace().nth(1) != Some("200") {
        return None;
    }
    lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("location")
            .then(|| Url::parse(value))?
    })
}

/// Where the service that forwards ports is asked, in a router's description from `location`,
/// and which service it is.
fn control(description: &str, location: &Url) -> Option<(Url, &'static str)> {
    // Only the router itself is asked.
    let on_router = |url: &Url| url.host.ip() == location.host.ip();
    let base = (element(description, "URLBase"))
        .and_then(|base| Url::parse(&unescape(base)))
        .filter(on_router)
        .unwrap_or_else(|| location.clone());
    let services: Vec<(String, String)> = elements(description, "service")
        .filter_map(|service| {
            let kind = unescape(element(service, "serviceType")?);
            let control = unescape(element(service, "controlURL")?);
            Some((kind.trim().to_owned(), control.trim().to_owned()))
        })
        .collect();
    SERVICES.into_iter().find_map(|wanted| {
        let (_, control) = services.iter().find(|(kind, _)| kind == wanted)?;
        let control = base.join(control).filter(on_router)?;
        Some((control, wanted))
    })
}

/// The contents of the first element `name` in `xml`.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    elements(xml, name).next()
}

/// The contents of the elements `name` in `xml` (which don't nest).
fn elements<'a>(xml: &'a str, name: &str) -> impl Iterator<Item = &'a str> {
    let (open, close) = (format!("<{name}"), format!("</{name}>"));
    let mut rest = xml;
    std::iter::from_fn(move || {
        loop {
            let after = &rest[rest.find(&open)? + open.len()..];
            rest = after;
            // `<name>` or `<name attributes>`, not `<named>` or `<name/>`.
            if !after.starts_with(['>', ' ', '\t', '\r', '\n']) {
                continue;
            }
            let start = after.find('>')? + 1;
            if after[..start].ends_with("/>") {
                continue;
            }
            let length = after[start..].find(&close)?;
            rest = &after[start + length + close.len()..];
            return Some(&after[start..start + length]);
        }
    })
}

/// XML text, with its entities replaced.
fn unescape(text: &str) -> String {
    let text = text.replace("&lt;", "<").replace("&gt;", ">");
    let text = text.replace("&quot;", "\"").replace("&apos;", "'");
    text.replace("&amp;", "&")
}

/// The router's answer when it won't.
#[derive(Debug)]
struct Fault {
    code: u16,
    description: String,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.code {
            606 => f.write_str("it doesn't let programs forward ports"),
            CONFLICT => f.write_str("it forwards the port to another computer"),
            728 => f.write_str("it forwards too many ports already"),
            code if self.description.is_empty() => write!(f, "error {code}"),
            code => write!(f, "error {code} ({})", self.description),
        }
    }
}

impl std::error::Error for Fault {}

/// The router's error code, if it's what went wrong.
fn fault(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<Fault>().map(|fault| fault.code)
}

/// Calls `action` of `service` at `control`; returns what the router answered.
fn soap(control: &Url, service: &str, action: &str, arguments: &[(&str, &str)]) -> Result<String> {
    let arguments: String = (arguments.iter())
        .map(|(name, value)| format!("<{name}>{value}</{name}>"))
        .collect();
    let body = format!(
        "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service}\">{arguments}</u:{action}></s:Body></s:Envelope>\r\n"
    );
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\n\
         Content-Length: {}\r\nSOAPAction: \"{service}#{action}\"\r\nConnection: close\r\n\r\n{body}",
        control.path,
        control.host,
        body.len(),
    );
    let (status, answer) = http(control.host, &request)?;
    let answer = String::from_utf8_lossy(&answer).into_owned();
    if status == 200 {
        return Ok(answer);
    }
    match element(&answer, "errorCode").and_then(|code| code.trim().parse().ok()) {
        Some(code) => {
            let description = element(&answer, "errorDescription").map(unescape);
            let description = description.unwrap_or_default().trim().to_owned();
            Err(Fault { code, description }.into())
        }
        None => bail!("{action}: HTTP {status}"),
    }
}

fn get(url: &Url) -> String {
    format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        url.path, url.host
    )
}

/// Sends an HTTP request to `host`; returns the status of the answer, and its body.
fn http(host: SocketAddrV4, request: &str) -> Result<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect_timeout(&host.into(), HTTP_TIMEOUT)
        .with_context(|| format!("connecting to {host}"))?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;
    stream.write_all(request.as_bytes())?;
    read_answer(&mut stream).with_context(|| format!("the answer from {host}"))
}

/// Reads an HTTP answer: its status, and its body.
fn read_answer(stream: &mut impl Read) -> Result<(u16, Vec<u8>)> {
    let (mut data, mut buf) = (Vec::new(), [0; 8192]);
    loop {
        if let Some(answer) = whole_answer(&data, false)? {
            return Ok(answer);
        }
        let len = stream.read(&mut buf)?;
        if len == 0 {
            return whole_answer(&data, true)?.context("it's cut short");
        }
        data.extend_from_slice(&buf[..len]);
        ensure!(data.len() <= MOST, "it's too long");
    }
}

/// An answer's status and body, once it's all there; `ended` says nothing more comes.
fn whole_answer(data: &[u8], ended: bool) -> Result<Option<(u16, Vec<u8>)>> {
    let Some(end) = find(data, b"\r\n\r\n") else {
        ensure!(!ended, "it's cut short");
        return Ok(None);
    };
    let head = std::str::from_utf8(&data[..end]).context("it isn't text")?;
    let body = &data[end + 4..];
    let mut lines = head.split("\r\n");
    let status = (lines.next())
        .and_then(|line| line.strip_prefix("HTTP/1."))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .context("it isn't HTTP")?;
    let header = |wanted: &str| {
        head.split("\r\n").skip(1).find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case(wanted)
                .then_some(value.trim())
        })
    };
    let complete = if header("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        dechunk(body)
    } else if let Some(length) = header("Content-Length") {
        let length: usize = length.parse().context("its length is no number")?;
        body.get(..length).map(<[u8]>::to_vec)
    } else {
        // It ends where the connection does.
        ended.then(|| body.to_vec())
    };
    match complete {
        Some(body) => Ok(Some((status, body))),
        None => {
            ensure!(!ended, "it's cut short");
            Ok(None)
        }
    }
}

/// The body sent in chunks, once they're all there.
fn dechunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let end = find(data, b"\r\n")?;
        let size = std::str::from_utf8(&data[..end]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        data = &data[end + 2..];
        if size == 0 {
            return Some(body);
        }
        body.extend_from_slice(data.get(..size)?);
        data = data.get(size.checked_add(2)?..)?;
    }
}

fn find(data: &[u8], what: &[u8]) -> Option<usize> {
    data.windows(what.len()).position(|window| window == what)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
    };

    /// The actions a router was asked for, and their arguments.
    type Asked = Arc<Mutex<Vec<(String, String)>>>;

    /// What miniupnpd describes, much shortened.
    const DESCRIPTION: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><specVersion><major>1</major><minor>0</minor></specVersion>
<device><deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
<serviceList><service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>
<serviceId>urn:upnp-org:serviceId:L3Forwarding1</serviceId><controlURL>/ctl/L3F</controlURL></service></serviceList>
<deviceList><device><deviceType>urn:schemas-upnp-org:device:WANDevice:1</deviceType>
<deviceList><device><deviceType>urn:schemas-upnp-org:device:WANConnectionDevice:1</deviceType>
<serviceList><service>
<serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
<serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId>
<controlURL>/ctl/IPConn</controlURL><eventSubURL>/evt/IPConn</eventSubURL><SCPDURL>/WANIPCn.xml</SCPDURL>
</service></serviceList></device></deviceList></device></deviceList></device></root>"#;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn urls_lead_where_they_say() {
        let location = url("http://192.168.1.1:5000/rootDesc.xml");
        assert_eq!(location.host, "192.168.1.1:5000".parse().unwrap());
        assert_eq!(location.path, "/rootDesc.xml");
        assert_eq!(url("HTTP://10.0.0.1").host, "10.0.0.1:80".parse().unwrap());
        assert_eq!(url("http://10.0.0.1").path, "/");
        for wrong in [
            "https://10.0.0.1/",
            "http://router.local/",
            "http://10.0.0.1:x/",
            "10.0.0.1",
        ] {
            assert_eq!(Url::parse(wrong), None, "{wrong}");
        }
        let joined = |reference| location.join(reference).unwrap();
        assert_eq!(
            joined("/ctl/IPConn"),
            url("http://192.168.1.1:5000/ctl/IPConn")
        );
        assert_eq!(
            joined("ctl/IPConn"),
            url("http://192.168.1.1:5000/ctl/IPConn")
        );
        assert_eq!(
            joined("http://192.168.1.1:80/x"),
            url("http://192.168.1.1/x")
        );
        let deeper = url("http://192.168.1.1/igd/desc.xml");
        assert_eq!(
            deeper.join("ctl").unwrap(),
            url("http://192.168.1.1/igd/ctl")
        );
    }

    #[test]
    fn answers_to_searches_say_where_to_look() {
        let answer = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\
                      USN: uuid:1::urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\nEXT:\r\n\
                      LOCATION: http://192.168.1.1:5000/rootDesc.xml\r\n\r\n";
        let expected = Some(url("http://192.168.1.1:5000/rootDesc.xml"));
        assert_eq!(location(answer.as_bytes()), expected);
        let sloppy = "HTTP/1.1 200 OK\nlocation:http://192.168.1.1:5000/rootDesc.xml\n\n";
        assert_eq!(location(sloppy.as_bytes()), expected);
        let search = search_request(SSDP, ROUTERS[0]);
        assert_eq!(location(search.as_bytes()), None);
        assert_eq!(
            location(b"HTTP/1.1 404 Not Found\r\nLocation: http://192.168.1.1/\r\n\r\n"),
            None
        );
    }

    #[test]
    fn descriptions_say_where_to_ask() {
        let location = url("http://192.168.1.1:5000/rootDesc.xml");
        let ip = "urn:schemas-upnp-org:service:WANIPConnection:1";
        let expected = (url("http://192.168.1.1:5000/ctl/IPConn"), ip);
        assert_eq!(control(DESCRIPTION, &location), Some(expected.clone()));
        // A router that connects by PPP.
        let ppp = DESCRIPTION.replace("WANIPConnection", "WANPPPConnection");
        let found = control(&ppp, &location).unwrap();
        assert_eq!(found.1, "urn:schemas-upnp-org:service:WANPPPConnection:1");
        // Version 2 comes first; URLBase is where relative URLs start.
        let both = DESCRIPTION.replace(
            "<serviceList><service>\n",
            "<serviceList><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:2</serviceType>\
             <controlURL>ctl/IP2</controlURL></service><service>\n",
        );
        let both = both.replace(
            "<specVersion>",
            "<URLBase>http://192.168.1.1:5001/</URLBase><specVersion>",
        );
        let found = control(&both, &location).unwrap();
        assert_eq!(found, (url("http://192.168.1.1:5001/ctl/IP2"), SERVICES[0]));
        // Nothing but the router is asked.
        let elsewhere = DESCRIPTION.replace("/ctl/IPConn", "http://203.0.113.9/ctl/IPConn");
        assert_eq!(control(&elsewhere, &location), None);
        assert_eq!(control("<root/>", &location), None);
    }

    #[test]
    fn xml_is_read_as_far_as_needed() {
        let xml =
            "<a><named>no</named><name/><name x=\"1\">one &amp; two</name><name>three</name></a>";
        let found: Vec<&str> = elements(xml, "name").collect();
        assert_eq!(found, ["one &amp; two", "three"]);
        assert_eq!(unescape(found[0]), "one & two");
        assert_eq!(element(xml, "missing"), None);
        assert_eq!(element("<name>cut short", "name"), None);
    }

    #[test]
    fn answers_are_read_however_they_come() {
        let read = |answer: &str| read_answer(&mut answer.as_bytes());
        let answer = read("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello and more").unwrap();
        assert_eq!(answer, (200, b"hello".to_vec()));
        let answer = read(
            "HTTP/1.1 500 Internal Server Error\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;x=y\r\n world\r\n0\r\n\r\n",
        );
        assert_eq!(answer.unwrap(), (500, b"hello world".to_vec()));
        let answer = read("HTTP/1.0 200 OK\r\nServer: x\r\n\r\nto the end").unwrap();
        assert_eq!(answer, (200, b"to the end".to_vec()));
        assert!(read("HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nhello").is_err());
        assert!(read("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel").is_err());
        assert!(read("SSH-2.0-OpenSSH\r\n\r\n").is_err());
        assert!(read("HTTP/1.1 200 OK\r\nContent-Le").is_err());
    }

    /// A router on this computer that answers HTTP requests with `answer` (given the path,
    /// the action and the body), and keeps the actions and bodies it was asked.
    fn router(
        answer: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
    ) -> (SocketAddrV4, Asked) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let asked = Arc::new(Mutex::new(Vec::new()));
        let kept = asked.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut data = Vec::new();
                let mut buf = [0; 4096];
                // The request, which is all there once its body is.
                let (head, body) = loop {
                    let len = stream.read(&mut buf).unwrap();
                    data.extend_from_slice(&buf[..len]);
                    let text = String::from_utf8_lossy(&data).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = (head.lines())
                            .find_map(|line| line.strip_prefix("Content-Length: "))
                            .map_or(0, |length| length.parse().unwrap());
                        if body.len() >= length || len == 0 {
                            break (head.to_owned(), body.to_owned());
                        }
                    }
                };
                let path = head.split_whitespace().nth(1).unwrap().to_owned();
                let action = (head.lines())
                    .find_map(|line| line.strip_prefix("SOAPAction: "))
                    .and_then(|action| action.trim_matches('"').split_once('#'))
                    .map_or(String::new(), |(_, action)| action.to_owned());
                let (status, answer) = answer(&path, &action, &body);
                kept.lock().unwrap().push((action, body));
                let answer = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\r\n{answer}",
                    answer.len()
                );
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        (addr, asked)
    }

    fn soap_fault(code: u16) -> (u16, String) {
        let fault = format!(
            "<s:Envelope><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring>\
             <detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode>\
             <errorDescription>Some &amp; other</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"
        );
        (500, fault)
    }

    /// What a router like miniupnpd answers; it only forwards until told to stop, and port
    /// 54287 is another computer's.
    fn igd(path: &str, action: &str, body: &str) -> (u16, String) {
        match (path, action) {
            ("/rootDesc.xml", "") => (200, DESCRIPTION.to_owned()),
            ("/ctl/IPConn", "AddPortMapping") if body.contains("<NewExternalPort>54287<") => soap_fault(CONFLICT),
            ("/ctl/IPConn", "AddPortMapping") if !body.contains("<NewLeaseDuration>0<") => soap_fault(ONLY_PERMANENT),
            ("/ctl/IPConn", "AddPortMapping" | "DeletePortMapping") => (200, "<ok/>".to_owned()),
            ("/ctl/IPConn", "GetExternalIPAddress") => (
                200,
                "<u:GetExternalIPAddressResponse xmlns:u=\"x\"><NewExternalIPAddress>203.0.113.7</NewExternalIPAddress>\
                 </u:GetExternalIPAddressResponse>"
                    .to_owned(),
            ),
            _ => (404, String::new()),
        }
    }

    #[test]
    fn routers_forward_when_asked() {
        let (addr, asked) = router(igd);
        let location = Url {
            host: addr,
            path: "/rootDesc.xml".into(),
        };
        let (mut mapping, lifetime) =
            Mapping::at(&location, 54287, Duration::from_secs(3600)).unwrap();
        assert_eq!(
            mapping.external,
            SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 54288)
        );
        assert_eq!((mapping.lease, lifetime), (0, LIFETIME));
        assert_eq!(mapping.renew().unwrap(), LIFETIME);
        mapping.delete();
        let asked = asked.lock().unwrap();
        let actions: Vec<&str> = asked.iter().map(|(action, _)| action.as_str()).collect();
        assert_eq!(
            actions,
            [
                "",
                "AddPortMapping",
                "AddPortMapping",
                "AddPortMapping",
                "GetExternalIPAddress",
                "AddPortMapping",
                "GetExternalIPAddress",
                "DeletePortMapping"
            ]
        );
        let (_, first) = &asked[1];
        assert!(first.contains("<NewExternalPort>54287</NewExternalPort><NewProtocol>UDP</NewProtocol><NewInternalPort>54287</NewInternalPort><NewInternalClient>127.0.0.1</NewInternalClient>"));
        assert!(first.contains("<NewLeaseDuration>3600</NewLeaseDuration>"));
        assert!(first.contains("xmlns:u=\"urn:schemas-upnp-org:service:WANIPConnection:1\""));
        let (_, last) = &asked[7];
        assert!(last.contains("<NewExternalPort>54288</NewExternalPort>"));
    }

    #[test]
    fn refusals_are_told() {
        let (addr, _) = router(|path, action, body| match action {
            "AddPortMapping" => soap_fault(606),
            "GetExternalIPAddress" => soap_fault(501),
            _ => igd(path, action, body),
        });
        let location = Url {
            host: addr,
            path: "/rootDesc.xml".into(),
        };
        let error = Mapping::at(&location, 1000, Duration::from_secs(3600))
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "it doesn't let programs forward ports");
        let fault = Fault {
            code: 501,
            description: "Some & other".into(),
        };
        assert_eq!(fault.to_string(), "error 501 (Some & other)");
        let location = Url {
            host: addr,
            path: "/missing.xml".into(),
        };
        let error = Mapping::at(&location, 1000, Duration::from_secs(3600))
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "it doesn't describe itself: HTTP 404");
    }
}
