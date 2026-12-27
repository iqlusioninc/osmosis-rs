"""Record additional historical pool proofs and v33 Go swap estimates."""

from urllib.parse import urlencode
import json
import sys
import time

import record


def quote(pool_id, token_in, token_out, amount, exact_in):
    if exact_in:
        route = "estimate/single_pool_swap_exact_amount_in"
        params = {"token_in": str(amount) + token_in, "token_out_denom": token_out}
    else:
        route = "estimate_out/single_pool_swap_exact_amount_out"
        params = {"token_in_denom": token_in, "token_out": str(amount) + token_out}
    result = record.go_query(f"{pool_id}/{route}?" + urlencode(params))
    return dict(pool_id=pool_id, token_in=token_in, token_out=token_out,
                amount=str(amount), exact_in=exact_in, expected=result)


def main():
    path = record.CRATE / "tests/fixtures"
    base = json.loads((path / f"osmosis-{record.HEIGHT}.json").read_text())
    cases = []
    for pool_id in [1, 2, 4, 6, 833]:
        if pool_id not in (1, 833):
            record.query("gamm", b"\x02" + pool_id.to_bytes(8, "big"))
        pool = record.go_query(f"pools/{pool_id}")["pool"]
        tokens = pool.get("pool_liquidity") or [a["token"] for a in pool["pool_assets"]]
        for first, second in [(tokens[0], tokens[1]), (tokens[1], tokens[0])]:
            a, b = first["denom"], second["denom"]
            record.query("poolmanager", f"\x04|{a}|{b}".encode())
            for exact_in, token in [(True, first), (False, second)]:
                for divisor in ([97, 3, 100_000] if pool_id == 833 else [97]):
                    amount = int(token["amount"]) // divisor
                    time.sleep(0.25)
                    case = quote(pool_id, a, b, amount, exact_in)
                    print(pool_id, exact_in, amount, case["expected"], flush=True)
                    cases.append(case)
    extra = {k: v for k, v in record.RESULTS.items() if k not in base}
    (path / f"gamm-{record.HEIGHT}.json").write_text(
        json.dumps(extra, sort_keys=True, separators=(",", ":")) + "\n")
    (path / f"go-gamm-{record.HEIGHT}.json").write_text(json.dumps(cases, indent=2) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 3 or any(not url.startswith("https://") for url in sys.argv[1:]):
        sys.exit("Usage: python3 scripts/record_gamm.py HTTPS_RPC_URL HTTPS_LCD_URL")
    main()
