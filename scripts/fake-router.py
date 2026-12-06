"""A home router that forwards ports when asked, for scripts/test-nat.sh. It answers PCP, NAT-PMP
and UPnP on its LAN address, as it's told to, and forwards with nftables: in table ip nat, chain
before, what comes in by its interface wan.

    fake-router.py LAN_ADDRESS WAN_ADDRESS ANSWERS

ANSWERS is a comma-separated list of: pcp, natpmp, upnp (the protocols it speaks); permanent (by
UPnP, it only forwards for ever); chunked (it sends HTTP in chunks); taken (port 54287 is another
computer's); refuse (it won't forward); none.
"""

import ipaddress
import re
import socket
import struct
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

lan, wan, answers = sys.argv[1], sys.argv[2], set(sys.argv[3].split(","))
TAKEN = 54287
started = time.monotonic()
# External port: (nftables rule handle, internal address, internal port).
forwards = {}
lock = threading.RLock()


def log(*what):
    print(*what, flush=True)


def seconds():
    """Seconds since it started, as PCP and NAT-PMP tell."""
    return int(time.monotonic() - started)


def free(external):
    """The port it forwards from, when asked for this one."""
    return external + 1 if "taken" in answers and external == TAKEN else external


def forward(external, client, internal, lifetime):
    with lock:
        stop(external)
        rule = ["iifname", "wan", "udp", "dport", str(external), "dnat", "to", f"{client}:{internal}"]
        done = subprocess.run(["nft", "--echo", "--handle", "add", "rule", "ip", "nat", "before", *rule],
                              capture_output=True, text=True, check=True)
        forwards[external] = (done.stdout.split("# handle ")[-1].strip(), client, internal)
    log("FORWARD", external, "to", f"{client}:{internal}", "for", f"{lifetime} s" if lifetime else "ever")


def stop(external):
    with lock:
        if external in forwards:
            handle, _, _ = forwards.pop(external)
            subprocess.run(["nft", "delete", "rule", "ip", "nat", "before", "handle", handle], check=True)
            log("STOP", external)


def stop_all(client, internal):
    with lock:
        for external, (_, to, port) in list(forwards.items()):
            if (to, port) == (client, internal):
                stop(external)


def pcp(request, sender):
    """The answer to a PCP request (RFC 6887): MAP, of UDP, only."""
    if len(request) < 60 or request[1] != 1 or request[36] != 17:
        return None
    (lifetime,) = struct.unpack(">I", request[4:8])
    client = str(ipaddress.IPv6Address(request[8:24]).ipv4_mapped)
    internal, external = struct.unpack(">HH", request[40:44])
    result = 0
    if "refuse" in answers:
        result, lifetime = 2, 30  # NOT_AUTHORIZED, for 30 s
    elif client != sender:
        result, lifetime = 12, 30  # ADDRESS_MISMATCH
    elif lifetime == 0:
        stop_all(client, internal)
    else:
        external, lifetime = free(external or internal), min(lifetime, 7200)
        forward(external, client, internal, lifetime)
    log("PCP", "result", result, "lifetime", lifetime)
    answer = bytearray(request[:60])
    answer[1:4] = bytes([0x81, 0, result])
    answer[4:8] = struct.pack(">I", lifetime)
    answer[8:12] = struct.pack(">I", seconds())
    answer[12:24] = bytes(12)
    answer[42:44] = struct.pack(">H", external)
    answer[44:60] = ipaddress.IPv6Address("::ffff:" + wan).packed
    return bytes(answer)


def nat_pmp(request, sender):
    """The answer to a NAT-PMP request (RFC 6886)."""
    if request[1] == 0:
        log("NAT-PMP", "address")
        return bytes([0, 128, 0, 0]) + struct.pack(">I", seconds()) + socket.inet_aton(wan)
    if request[1] != 1 or len(request) < 12:
        return None
    internal, external, lifetime = struct.unpack(">HHI", request[4:12])
    result = 0
    if "refuse" in answers:
        result, external, lifetime = 2, 0, 0  # Not Authorized/Refused
    elif lifetime == 0:
        stop_all(sender, internal)
        external = 0
    else:
        external, lifetime = free(external or internal), min(lifetime, 7200)
        forward(external, sender, internal, lifetime)
    log("NAT-PMP", "result", result, "lifetime", lifetime)
    return bytes([0, 129]) + struct.pack(">HIHHI", result, seconds(), internal, external, lifetime)


def pcp_and_nat_pmp():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind((lan, 5351))
    while True:
        request, (sender, port) = s.recvfrom(1100)
        answer = None
        if request[:1] == b"\x02" and "pcp" in answers:
            answer = pcp(request, sender)
        elif request[:1] == b"\x02" and len(request) > 1:
            # A router of NAT-PMP only: UNSUPP_VERSION.
            log("PCP", "unsupported")
            answer = bytes([0, 128 + request[1] % 128, 0, 1]) + struct.pack(">I", seconds())
        elif request[:1] == b"\x00" and len(request) > 1 and "natpmp" in answers:
            answer = nat_pmp(request, sender)
        if answer:
            s.sendto(answer, (sender, port))


DESCRIPTION = """<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><specVersion><major>1</major><minor>0</minor></specVersion>
<device><deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType><friendlyName>fake</friendlyName>
<deviceList><device><deviceType>urn:schemas-upnp-org:device:WANDevice:1</deviceType>
<deviceList><device><deviceType>urn:schemas-upnp-org:device:WANConnectionDevice:1</deviceType>
<serviceList><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
<serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId><controlURL>/ctl/IPConn</controlURL>
<eventSubURL>/evt/IPConn</eventSubURL><SCPDURL>/WANIPCn.xml</SCPDURL></service></serviceList>
</device></deviceList></device></deviceList></device></root>"""

ENVELOPE = ('<?xml version="1.0"?>\r\n<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" '
            's:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>{}</s:Body></s:Envelope>\r\n')


class Igd(BaseHTTPRequestHandler):
    """UPnP's Internet Gateway Device, much like miniupnpd."""

    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def answer(self, status, body):
        body = body.encode()
        self.send_response(status)
        self.send_header("Content-Type", 'text/xml; charset="utf-8"')
        if "chunked" in answers:
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for i in range(0, len(body), 100):
                part = body[i:i + 100]
                self.wfile.write(b"%x\r\n" % len(part) + part + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
        else:
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    def done(self, action, arguments=""):
        response = f'<u:{action}Response xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:1">'
        self.answer(200, ENVELOPE.format(f"{response}{arguments}</u:{action}Response>"))

    def fault(self, code, description):
        detail = (f'<UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>{code}</errorCode>'
                  f"<errorDescription>{description}</errorDescription></UPnPError>")
        fault = f"<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>{detail}</detail></s:Fault>"
        self.answer(500, ENVELOPE.format(fault))

    def do_GET(self):
        log("UPNP", "GET", self.path)
        if self.path == "/rootDesc.xml":
            self.answer(200, DESCRIPTION)
        else:
            self.answer(404, "")

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0))).decode()
        action = self.headers.get("SOAPAction", "").strip('"').split("#")[-1]
        arguments = dict(re.findall(r"<New(\w+)>(.*?)</New\1>", body))
        log("UPNP", action, " ".join(f"{name}={value}" for name, value in arguments.items()))
        if self.path != "/ctl/IPConn":
            return self.answer(404, "")
        if action == "AddPortMapping":
            external, lease = int(arguments["ExternalPort"]), int(arguments["LeaseDuration"])
            if "refuse" in answers or arguments["InternalClient"] != self.client_address[0]:
                return self.fault(606, "Action not authorized")
            if "taken" in answers and external == TAKEN:
                return self.fault(718, "ConflictInMappingEntry")
            if "permanent" in answers and lease != 0:
                return self.fault(725, "OnlyPermanentLeasesSupported")
            forward(external, arguments["InternalClient"], int(arguments["InternalPort"]), lease)
            return self.done(action)
        if action == "GetExternalIPAddress":
            return self.done(action, f"<NewExternalIPAddress>{wan}</NewExternalIPAddress>")
        if action == "DeletePortMapping":
            stop(int(arguments["ExternalPort"]))
            return self.done(action)
        self.fault(401, "Invalid Action")


def ssdp():
    """Answers searches for routers."""
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("", 1900))
    group = socket.inet_aton("239.255.255.250") + socket.inet_aton(lan)
    s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, group)
    while True:
        request, sender = s.recvfrom(2048)
        lines = request.decode(errors="replace").split("\r\n")
        target = next((line.split(":", 1)[1].strip() for line in lines if line.lower().startswith("st:")), "")
        if not lines[0].startswith("M-SEARCH") or "InternetGatewayDevice" not in target:
            continue
        log("SSDP", "search from", sender[0], "for", target)
        answer = (f"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nST: {target}\r\nUSN: uuid:fake::{target}\r\n"
                  f"EXT:\r\nSERVER: Linux UPnP/1.1 fake/1\r\nLOCATION: http://{lan}:5000/rootDesc.xml\r\n\r\n")
        s.sendto(answer.encode(), sender)


runs = []
if answers & {"pcp", "natpmp"}:
    runs.append(pcp_and_nat_pmp)
if "upnp" in answers:
    runs += [ssdp, ThreadingHTTPServer((lan, 5000), Igd).serve_forever]
for run in runs:
    threading.Thread(target=run, daemon=True).start()
log("Router up, answering", ", ".join(sorted(answers)))
threading.Event().wait()
