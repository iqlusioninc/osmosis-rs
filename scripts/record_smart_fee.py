"""Record a delegated swap paying a registered non-native fee on osmosis-1."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_269_755
    record.HASH = "C6EE2CE028A0E2F31284FD17CFF150E233CCABE25499B1F4C9AE3A53E29E14C9"
    record.record_chain()
    record.memo_params()
    owner = b"osmo1tjg0kxcxdn4t589dzxml255c57fsr9w75cgj83"
    address = bytes.fromhex("5c90fb1b066ceaba1cad11b7f55298a7930195de")
    denom = b"ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
    collector = hashlib.sha256(b"non_native_fee_collector").digest()[:20]
    record.query("params", b"smartaccount/IsSmartAccountActive")
    record.query("smartaccount", b"[2]|" + owner + b"|611205|")
    record.query("txfees", b"base_denom")
    record.query("txfees", b"fee_tokens" + denom)
    record.query("bank", b"\x02\x14" + address + denom)
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("acc", b"\x01" + address, height)
        record.query("bank", b"\x02\x14" + collector + denom, height)
    dest = record.CRATE / f"tests/fixtures/smart-fee-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_smart_fee.py HTTPS_RPC_URL")
    main()
