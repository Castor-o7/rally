#!/usr/bin/env python3
"""Listens where `marshal-daemon --tls` would, and lets in only a caller with its token. Without `--tls` it stops."""
import hashlib, os, secrets, socket, ssl, subprocess, sys, threading, time

if sys.argv[1:] != ["--tls"]:
    sys.exit("a Marshal that asks for no token")
config = os.path.join(os.environ["XDG_CONFIG_HOME"], "marshal")
tls = os.path.join(os.environ["MARSHAL_STATE_DIR"], "tls")
os.makedirs(tls, exist_ok=True)
cert, key, kept = os.path.join(tls, "cert"), os.path.join(tls, "key"), os.path.join(config, "local-token")
if not os.path.exists(kept):
    with open(os.open(kept, os.O_WRONLY | os.O_CREAT, 0o600), "w") as out:
        out.write(secrets.token_urlsafe(32) + "\n")
token = open(kept).read().strip()
if not os.path.exists(cert):
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes",
                    "-days", "2", "-subj", "/CN=marshal", "-keyout", key, "-out", cert], check=True, capture_output=True)
der = ssl.PEM_cert_to_DER_cert(open(cert).read())
with open(os.path.join(tls, "fingerprint"), "w") as out:
    out.write(hashlib.sha256(der).hexdigest() + "\n")
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)


def answer(plain, known):
    try:
        with context.wrap_socket(plain, server_side=True) as caller:
            caller.settimeout(5)
            asked = b""
            while b"\r\n\r\n" not in asked:
                got = caller.recv(4096)
                if not got:
                    return
                asked += got
            ours = f"authorization: bearer {token}".lower().encode() in asked.lower()
            caller.sendall(f"HTTP/1.1 {known if ours else '401 Unauthorized'}\r\nContent-Length: 0\r\n\r\n".encode())
    except OSError:
        pass


def listen(name, known):
    host, port = os.environ[name].rsplit(":", 1)
    server = socket.create_server((host, int(port)))

    def take():
        while True:
            threading.Thread(target=answer, args=(server.accept()[0], known), daemon=True).start()

    threading.Thread(target=take, daemon=True).start()


listen("MARSHAL_MYKO_BIND", "404 Not Found")
listen("MARSHAL_BIND", "101 Switching Protocols")
listen("MARSHAL_HOOK_BIND", "404 Not Found")
print("marshal-daemon listening on", os.environ["MARSHAL_BIND"], flush=True)
print(sorted(k for k in os.environ if k.startswith(("RALLY_", "MARSHAL_", "MYKO_", "PG"))), flush=True)
time.sleep(3600)
