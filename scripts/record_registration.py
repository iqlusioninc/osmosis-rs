"""Record v33 AllOf registration and rotation with authenticated keeper states."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_257_884
    record.HASH = "EB86ED074094DFEBCE887E01986B368B2699FAC0464EED7BB174D1513F3A1F5F"
    record.record_chain(count=2)
    record.memo_params()
    address = bytes.fromhex("f0d4170b0c32504dea624ecae617689dd4798841")
    owner = b"osmo17r2pwzcvxfgym6nzfm9wv9mgnh28nzzprvns4u"
    record.query("params", b"smartaccount/IsSmartAccountActive")
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("acc", b"\x01" + address, height)
        record.account_index(3_808_714, height)
        for account in (address, collector):
            record.query("bank", b"\x02\x14" + account + b"uosmo", height)
        record.query("wasm", b"\x08", height)
        record.query("smartaccount", b"[1]|", height)
        record.query("smartaccount", b"[2]|" + owner + b"|611200|", height)
    dest = record.CRATE / f"tests/fixtures/register-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def rotation():
    record.RESULTS.clear()
    record.HEIGHT = 79_259_561
    record.HASH = "462B1C522A30D57D7E826E0E53CA3799220BE2F14F43FFFB0D7B11C1E1BD5B64"
    record.record_chain(count=2)
    record.memo_params()
    address = bytes.fromhex("f672ac6aa12cd0b35ec3aec3aa8a61a7ff72c551")
    owner = b"osmo17ee2c64p9ngtxhkr4mp64znp5llh9323sxlm79"
    denom = b"factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC"
    collector = hashlib.sha256(b"non_native_fee_collector").digest()[:20]
    record.query("params", b"smartaccount/IsSmartAccountActive")
    record.query("txfees", b"base_denom")
    record.query("txfees", b"fee_tokens" + denom)
    for account in (address, collector):
        record.query("bank", b"\x02\x14" + account + denom)
    record.query("tokenfactory", b"denoms|" + denom + b"|beforesendhook")
    record.query("wasm", b"\x08")
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("acc", b"\x01" + address, height)
        record.account_index(2_004_990, height)
        record.query("smartaccount", b"[1]|", height)
        for index in (b"602722", b"611201"):
            record.query("smartaccount", b"[2]|" + owner + b"|" + index + b"|", height)
    dest = record.CRATE / f"tests/fixtures/register-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_registration.py HTTPS_RPC_URL")
    main()
    rotation()
