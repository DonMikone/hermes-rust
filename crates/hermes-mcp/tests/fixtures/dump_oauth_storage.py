"""Dump the on-disk OAuth storage bytes upstream Hermes writes (pin b071c23b).

Run from the upstream checkout with its venv:
    cd /tmp/hermes-upstream && /tmp/hermes-py/bin/python \
        <repo>/crates/hermes-mcp/tests/fixtures/dump_oauth_storage.py > <repo>/crates/hermes-mcp/tests/fixtures/oauth_storage.json
"""
import asyncio
import json
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, ".")

from mcp.shared.auth import OAuthClientInformationFull, OAuthMetadata, OAuthToken  # noqa: E402

from tools.mcp.auth.storage import HermesTokenStorage  # noqa: E402


async def main() -> None:
    home = Path(tempfile.mkdtemp())
    store = HermesTokenStorage("my srv/é", hermes_home=home)
    store.bind_issuer("https://auth.example.com")
    await store.set_tokens(OAuthToken(access_token="at-1", token_type="bearer", scope="read write", refresh_token="rt-1"))
    await store.set_client_info(OAuthClientInformationFull(
        client_id="dcr-client", client_secret="s3cret", redirect_uris=["http://127.0.0.1:27890/callback"],
        client_name="Hermes Agent", token_endpoint_auth_method=None))
    store.save_oauth_metadata(OAuthMetadata(
        issuer="https://auth.example.com", authorization_endpoint="https://auth.example.com/authorize",
        token_endpoint="https://auth.example.com/token", registration_endpoint="https://auth.example.com/register",
        code_challenge_methods_supported=["S256"]), server="https://auth.example.com")
    configured = HermesTokenStorage("configured", hermes_home=home)
    configured.write_configured_client_info(OAuthClientInformationFull(
        client_id="cfg-client", client_secret="cfg-secret", redirect_uris=["http://127.0.0.1:27890/callback"],
        token_endpoint_auth_method="client_secret_post"))
    token_dir = home / "mcp-tokens"
    files = {p.name: p.read_text() for p in sorted(token_dir.iterdir()) if p.suffix == ".json"}
    json.dump({"server": "my srv/é", "files": files}, sys.stdout, indent=2, sort_keys=True)
    sys.stdout.write("\n")


asyncio.run(main())
