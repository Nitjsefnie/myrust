#!/usr/bin/env python3
"""Writes certificates and what OpenSSL says of them: crates/x509/tests/x509_vfy.tsv.

Usage: x509_cases.py OUTPUT
Needs OpenSSL 3.5 on the PATH, the version that MySQL 9.7 comes with. The keys are made anew and thrown away. First the certificates and
revocation lists, name and base64; then the cases: the purpose (`client`, `server` or `-`), OpenSSL's answer at NOW (`OK` or the first
error), the certificate, the trusted ones, those sent along and the revocation lists, by name. Without a purpose the certificate is
trusted itself, as MySQL does it with the one of the server.
"""
import base64
import pathlib
import re
import subprocess
import sys
import tempfile

NOW = 1_750_000_000  # 2025-06-15
START, END = "20240101000000Z", "20340101000000Z"
CA = "basicConstraints=critical,CA:TRUE\nsubjectKeyIdentifier=hash\nkeyUsage=critical,keyCertSign,cRLSign\n"
LEAF = "basicConstraints=CA:FALSE\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n"


def openssl(*args, check=True):
    """Its output, errors included."""
    done = subprocess.run(["openssl", *args], capture_output=True, text=True, check=False)
    assert not check or done.returncode == 0, done.stderr
    return done.stdout + done.stderr


class Maker:
    """Certificates in one directory, by name."""

    def __init__(self, directory):
        self.dir = pathlib.Path(directory)
        self.serial = 1

    def path(self, name):
        """A file of it."""
        return str(self.dir / name)

    def key(self, name, algorithm):
        """The key of a name, made on first use."""
        path = self.path(name + ".key")
        if not pathlib.Path(path).exists():
            kind = {"rsa": ["RSA", "-pkeyopt", "rsa_keygen_bits:2048"], "ed": ["ED25519"]}
            args = kind.get(algorithm, ["EC", "-pkeyopt", "ec_paramgen_curve:P-256"])
            openssl("genpkey", "-algorithm", *args, "-out", path)
        return path

    def cert(self, name, issuer, extensions="", **how):
        """`extensions` empty: version 1. `issuer` is the name of a certificate, which may be this one."""
        self.serial += 1
        conf = self.path("conf")
        pathlib.Path(conf).write_text(f"[req]\ndistinguished_name=dn\n[dn]\n[x]\n{extensions}", encoding="utf-8")
        args = ["req", "-new", "-config", conf, "-subj", how.get("subject", "/C=CZ/CN=" + name), "-utf8"]
        args += ["-x509", "-extensions", "x"] if extensions else ["-x509v1", "-x509"]
        args += ["-key", self.key(how.get("key", name), how.get("algorithm")), "-out", self.path(name)]
        args += ["-not_before", how.get("start", START), "-not_after", how.get("end", END)]
        args += ["-set_serial", str(how.get("serial", self.serial)), "-" + how.get("digest", "sha256")]
        if issuer != name:
            args += ["-CA", self.path(issuer), "-CAkey", self.path(how.get("issuer_key", issuer) + ".key")]
        openssl(*args)

    def crl(self, name, issuer, *revoked, **how):
        """A revocation list with the serial numbers of these certificates."""
        conf, index = self.path("conf"), self.path("index")
        pathlib.Path(index).write_text("", encoding="utf-8")
        pathlib.Path(conf).write_text(
            f"[ca]\ndefault_ca=d\n[d]\ndatabase={index}\ndefault_md=sha256\n[x]\n{how.get('extensions', '')}\n"
            "authorityKeyIdentifier=keyid\n",
            encoding="utf-8",
        )
        signer = ["-config", conf, "-cert", self.path(issuer), "-keyfile", self.path(how.get("key", issuer) + ".key")]
        for certificate in revoked:
            openssl("ca", *signer, "-revoke", self.path(certificate))
        times = ["-crl_lastupdate", how.get("start", START), "-crl_nextupdate", how.get("end", END)]
        openssl("ca", *signer, "-gencrl", "-crlexts", "x", *times, "-out", self.path(name))

    def answer(self, purpose, now, certificate, trusted, untrusted, crls):
        """What `openssl verify` says first."""
        args = ["verify", "-attime", str(now), "-no-CApath", "-no-CAstore"]
        args += ["-purpose", "ssl" + purpose] if purpose != "-" else []
        for option, names in [("-CAfile", trusted), ("-untrusted", untrusted), ("-CRLfile", crls)]:
            if names:
                text = "".join(pathlib.Path(self.path(name)).read_text(encoding="ascii") for name in names)
                pathlib.Path(self.path("bundle" + option)).write_text(text, encoding="ascii")
                args += [option, self.path("bundle" + option)]
        args += ["-crl_check_all"] if crls else []
        args += [] if trusted else ["-no-CAfile"]
        said = openssl(*args, self.path(certificate), check=False)
        error = re.search(r"error \d+ at \d+ depth lookup: (.*)", said)
        assert error or said.endswith(": OK\n"), said
        return error[1] if error else "OK"

    def text(self, name):
        """A file in base64."""
        text = pathlib.Path(self.path(name)).read_text(encoding="ascii")
        body = re.search(r"-----BEGIN [^-]*-----(.*?)-----END", text, re.DOTALL)
        assert body, text
        return base64.b64encode(base64.b64decode(body[1])).decode()


def make(maker):
    """All that the cases need."""
    cert, crl = maker.cert, maker.crl
    cert("root", "root", CA)
    cert("v1root", "v1root")
    cert("rsaroot", "rsaroot", CA, algorithm="rsa")
    cert("oldroot", "oldroot", CA, end="20250101000000Z")
    cert("mimic", "mimic", CA, subject="/C=CZ/CN=root")
    cert("nosign", "nosign", "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,cRLSign\n")
    cert("nocrlsign", "nocrlsign", "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\n")
    cert("noconstraints", "noconstraints", "keyUsage=critical,keyCertSign\n")
    cert("middle", "root", CA)
    cert("below", "middle", CA)
    cert("short", "root", CA.replace("CA:TRUE", "CA:TRUE,pathlen:0"))
    cert("belowshort", "short", CA)
    cert("v1middle", "root")
    cert("clientca", "root", CA + "extendedKeyUsage=clientAuth\n")
    cert("spaced", "spaced", CA, subject="/C=CZ/CN=Some  Big CA ")
    for name, issuer in [("leaf", "root"), ("deep", "middle"), ("deeper", "below"), ("tooshort", "belowshort"),
                         ("ofv1", "v1root"), ("ofv1middle", "v1middle"), ("ofrsa", "rsaroot"), ("ofold", "oldroot"),
                         ("ofnosign", "nosign"), ("ofnoconstraints", "noconstraints"), ("ofnocrlsign", "nocrlsign"),
                         ("ofclientca", "clientca"), ("ofleaf", "leaf"), ("oflist", "root")]:
        cert(name, issuer, LEAF)
        cert("v1" + name, issuer)
    cert("selfleaf", "selfleaf", LEAF)
    cert("v1self", "v1self")
    cert("v1expired", "root", end="20250101000000Z")
    cert("expired", "root", LEAF, end="20250101000000Z")
    cert("v1future", "root", start="20300101000000Z")
    cert("v1forged", "mimic")
    cert("v1rsa", "rsaroot", algorithm="rsa", digest="sha384")
    cert("v1ed", "root", algorithm="ed")
    cert("sha1", "rsaroot", LEAF, digest="sha1")
    cert("serverauth", "root", LEAF + "extendedKeyUsage=serverAuth\n")
    cert("critical", "root", LEAF + "1.2.3.4=critical,DER:0500\n")
    point = "URI:http://crl.test/a"
    cert("withpoint", "root", LEAF + f"crlDistributionPoints={point}\n")
    # Another spelling of the issuer's name, which counts as the same
    cert("respaced", "respaced", CA, subject="/C=CZ/CN=some big ca", key="spaced")
    cert("v1spaced", "respaced", issuer_key="spaced")
    crl("crl", "root")
    crl("crlrevoked", "root", "v1leaf", "leaf", "middle")
    crl("crlold", "root", end="20250101000000Z")
    crl("crlfuture", "root", start="20300101000000Z")
    crl("crlnewer", "root", "v1leaf", start="20250101000000Z")
    crl("crlmiddle", "middle")
    crl("crlmiddlerevoked", "middle", "v1deep")
    crl("crlnocrlsign", "nocrlsign")
    crl("crluser", "root", extensions="issuingDistributionPoint=critical,@p\n[p]\nonlyuser=TRUE\n[y]")
    crl("crlca", "root", extensions="issuingDistributionPoint=critical,@p\n[p]\nonlyCA=TRUE\n[y]")
    crl("crlpoint", "root", extensions=f"issuingDistributionPoint=critical,@p\n[p]\nfullname={point}\n[y]")


# Purpose, certificate, trusted, sent along, revocation lists
CASES = [
    *[(purpose, kind + name, trusted, sent, [])
      for kind in ["", "v1"] for purpose in ["server", "client", "-"]
      for name, trusted, sent in [
          ("leaf", ["root"], []), ("leaf", ["v1root"], []), ("leaf", ["mimic"], []), ("leaf", ["mimic", "root"], []),
          ("leaf", ["v1root"], ["root"]), ("leaf", [], ["root"]),
          ("deep", ["root"], ["middle"]), ("deep", ["root", "middle"], []), ("deep", ["middle"], []), ("deep", ["root"], []),
          ("deeper", ["root"], ["middle", "below"]), ("deeper", ["root"], ["below", "middle", "leaf"]),
          ("deeper", ["middle"], ["below"]), ("tooshort", ["root"], ["belowshort", "short"]), ("ofv1", ["v1root"], []),
          ("ofv1middle", ["root"], ["v1middle"]), ("ofrsa", ["rsaroot"], []), ("ofold", ["oldroot"], []),
          ("ofnosign", ["nosign"], []), ("ofnoconstraints", ["noconstraints"], []), ("ofclientca", ["root"], ["clientca"]),
          ("ofleaf", ["root"], ["leaf"]), ("expired", ["root"], []),
      ]],
    *[(purpose, name, trusted, [], [])
      for purpose in ["server", "client", "-"]
      for name, trusted in [
          ("selfleaf", []), ("selfleaf", ["selfleaf"]), ("selfleaf", ["root"]), ("v1self", []), ("v1self", ["v1self"]),
          ("root", ["root"]), ("root", []), ("middle", ["middle"]), ("middle", ["middle", "root"]), ("v1future", ["root"]),
          ("v1forged", ["root"]), ("v1rsa", ["rsaroot"]), ("v1ed", ["root"]), ("serverauth", ["root"]), ("critical", ["root"]),
          ("v1spaced", ["spaced"]), ("v1leaf", ["v1leaf"]), ("nosign", ["nosign"]),
      ]],
    ("-", "sha1", ["rsaroot"], [], []),
    *[(purpose, name, trusted, sent, crls)
      for purpose in ["server", "-"]
      for name, trusted, sent, crls in [
          ("v1leaf", ["root"], [], ["crl"]), ("leaf", ["root"], [], ["crl"]), ("v1leaf", ["root"], [], ["crlrevoked"]),
          ("v1leaf", ["root"], [], ["crlold"]), ("v1leaf", ["root"], [], ["crlfuture"]), ("v1leaf", ["root"], [], ["crlmiddle"]),
          ("v1leaf", ["root"], [], ["crl", "crlnewer"]), ("v1leaf", ["root"], [], ["crlold", "crl"]),
          ("v1deep", ["root"], ["middle"], ["crl", "crlmiddle"]), ("v1deep", ["root"], ["middle"], ["crlmiddle"]),
          ("v1deep", ["root"], ["middle"], ["crlrevoked", "crlmiddle"]),
          ("v1deep", ["root"], ["middle"], ["crl", "crlmiddlerevoked"]), ("v1ofnocrlsign", ["nocrlsign"], [], ["crlnocrlsign"]),
          ("v1leaf", ["root"], [], ["crluser"]), ("v1leaf", ["root"], [], ["crlca"]), ("v1leaf", ["root"], [], ["crlpoint"]),
          ("v1deep", ["root"], ["middle"], ["crluser", "crlmiddle"]), ("v1deep", ["root"], ["middle"], ["crlca", "crlmiddle"]),
          ("withpoint", ["root"], [], ["crlpoint"]), ("root", ["root"], [], ["crlmiddle"]),
      ]],
]


def main():
    """Makes them and asks OpenSSL."""
    (output,) = sys.argv[1:]
    with tempfile.TemporaryDirectory() as directory:
        maker = Maker(directory)
        make(maker)
        cases, used = [], set()
        for purpose, certificate, trusted, *others in CASES:
            lists = [trusted + [certificate] if purpose == "-" else trusted, *others]
            answer = maker.answer(purpose, NOW, certificate, *lists)
            cases.append("\t".join([purpose, answer, certificate, *map(",".join, lists)]))
            used.update([certificate], *lists)
        rows = [f"{name}\t{maker.text(name)}" for name in sorted(used)] + cases
        pathlib.Path(output).write_text("\n".join(rows) + "\n", encoding="ascii")


main()
