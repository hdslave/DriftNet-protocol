#!/usr/bin/env python3
"""Describe DriftOS's RTP flows. This utility does not synchronize a clock."""
import argparse
from ipaddress import IPv4Address, IPv4Network
from pathlib import Path
import re
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=IPv4Address, required=True,
                        help="sender's Ethernet IPv4 address")
    parser.add_argument("--destination", type=IPv4Address, default="239.16.0.16")
    parser.add_argument("--buses", action="store_true", help="include the optional six-channel bus flow")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--grandmaster", help="PTPv2 grandmaster EUI-64, only for a synchronized sender")
    parser.add_argument("--domain", type=int, help="PTPv2 domain, only with --grandmaster")
    args = parser.parse_args()
    if args.source.is_multicast or args.source.is_unspecified or args.source.is_reserved:
        parser.error("source must be a unicast address")
    if args.destination.is_reserved or args.destination.is_unspecified:
        parser.error("invalid destination")
    addr = str(args.destination)
    if args.destination.is_multicast:
        if args.destination not in IPv4Network("239.0.0.0/8"):
            parser.error("DriftOS multicast must use 239.x.x.x")
        addr += "/1"
    clock = []
    if args.grandmaster is not None or args.domain is not None:
        if not re.fullmatch(r"[0-9a-fA-F]{2}(-[0-9a-fA-F]{2}){7}", args.grandmaster or ""):
            parser.error("expected an eight-octet grandmaster ID with hyphens")
        if args.domain is None or not 0 <= args.domain <= 127:
            parser.error("specify the domain number from 0 to 127")
        clock = [f"a=ts-refclk:ptp=IEEE1588-2008:{args.grandmaster.upper()}:{args.domain}",
                 "a=mediaclk:direct=0"]
    args.out.mkdir(parents=True, exist_ok=True)
    session = time.time_ns()
    for flow, width in enumerate((8, 8, 6) if args.buses else (8, 8)):
        tracks = f"{flow*8+1:02d}-{flow*8+width:02d}"
        lines = ["v=0", f"o=- {session+flow} 1 IN IP4 {args.source}", f"s=SPante {tracks}",
                 f"c=IN IP4 {addr}", "t=0 0", f"m=audio {5004+2*flow} RTP/AVP 96",
                 f"a=rtpmap:96 L24/48000/{width}", "a=ptime:1", "a=sendonly", *clock]
        path = args.out / f"spante-{tracks}.sdp"
        path.write_bytes(("\r\n".join(lines)+"\r\n").encode("ascii"))
        print(path)


if __name__ == "__main__":
    main()
