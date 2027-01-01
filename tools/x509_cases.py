#!/usr/bin/env python3
"""Writes crates/tls/src/x509_cases.tsv: certificates and what OpenSSL says of them. Usage: x509_cases.py STD_DATA

STD_DATA is mysql-test/std_data of MySQL. Every certificate there is checked against every authority there, with and without the revocation
lists; the chains that a test suite never has (authorities that are none, lengths exceeded, things altered) are made here, with keys that are
thrown away. Lines: `file NAME BASE64`, and `case LEAF OTHERS ROOTS LISTS PURPOSE TIME VERDICT`, where several names stand with a comma between.
"""

import base64
import itertools
import pathlib
import re
import subprocess
import sys
import tempfile

OUTPUT = pathlib.Path(__file__).resolve().parent.parent / "crates/tls/src/x509_cases.tsv"
NOW = 1798794740  # 2027-01-01
DAY = 86400
AUTHORITY = "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign"
LEAF = "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature"
FROM, UNTIL = "20260101000000Z", "20360101000000Z"


def openssl(*args: object, text: str | None = None) -> str:
    done = subprocess.run(["openssl", *map(str, args)], input=text, capture_output=True, text=True, check=False)
    if done.returncode and args[0] != "verify":
        sys.exit(f"openssl {args}: {done.stderr}")
    return done.stdout + done.stderr


class Maker:
    """Certificates, lists and cases in a directory of their own"""

    def __init__(self, where: pathlib.Path) -> None:
        self.dir = where
        self.files: dict[str, str] = {}
        self.cases: list[tuple[str, ...]] = []
        self.issuers: dict[str, str] = {}

    def key(self, name: str, kind: str = "EC") -> pathlib.Path:
        path = self.dir / f"{name}.key"
        if not path.exists():
            options = {"EC": ["-pkeyopt", "ec_paramgen_curve:P-256"], "RSA": ["-pkeyopt", "rsa_keygen_bits:2048"]}
            openssl("genpkey", "-algorithm", kind, *options.get(kind, []), "-out", path)
        return path

    def take(self, name: str, path: pathlib.Path, kind: str = "x509") -> None:
        openssl(kind, "-in", path, "-outform", "DER", "-out", self.dir / "der")
        self.put(name, (self.dir / "der").read_bytes(), kind)

    def put(self, name: str, der: bytes, kind: str = "x509") -> None:
        """A file as it is, also one that is no certificate any more"""
        self.files[name] = base64.b64encode(der).decode()
        label = "X509 CRL" if kind == "crl" else "CERTIFICATE"
        body = base64.encodebytes(der).decode()
        (self.dir / f"{name}.pem").write_text(f"-----BEGIN {label}-----\n{body}-----END {label}-----\n", encoding="ascii")

    def certificate(self, name: str, issuer: str | None, extensions: str | None, **how: object) -> None:
        """Issued by `issuer`, or by itself. `extensions` of None makes one of version 1."""
        owner = str(how.get("key", name))
        key = self.key(owner, str(how.get("kind", "EC")))
        subject = f"/CN={how.get('subject', name)}"
        dates = ["-not_before", how.get("start", FROM), "-not_after", how.get("end", UNTIL)]
        args: list[object] = ["-set_serial", how.get("serial", len(self.files) + 1), *dates, *how.get("options", [])]
        if issuer:
            args += ["-CA", self.dir / f"{issuer}.pem", "-CAkey", self.key(self.issuers[issuer])]
        elif extensions is not None:
            args += ["-signkey", key]
        pem = self.dir / f"{name}.pem"
        if extensions is None:
            openssl("req", "-x509", "-x509v1", "-config", "/dev/null", "-key", key, "-subj", subject, *args, "-out", pem)
        else:
            (self.dir / "ext").write_text(extensions + "\n", encoding="ascii")
            request = openssl("req", "-new", "-key", key, "-subj", subject)
            openssl("x509", "-req", *args, "-extfile", self.dir / "ext", "-out", pem, text=request)
        self.issuers[name] = owner
        self.take(name, pem)

    def revocation(self, name: str, issuer: str, serials: list[int], **how: object) -> None:
        (self.dir / "index").write_text("".join(f"R\t360101000000Z\t260201000000Z\t{n:02X}\tunknown\t/CN=x\n" for n in serials),
                                        encoding="ascii")
        (self.dir / "ca.cnf").write_text(f"[ca]\ndefault_ca=a\n[a]\ndatabase={self.dir}/index\ndefault_md=sha256\n[ext]\n"
                                         f"{how.get('extensions', '')}\n", encoding="ascii")
        pem = self.dir / f"{name}.pem"
        extra = ["-crlexts", "ext"] if how.get("extensions") else []
        openssl("ca", "-gencrl", "-config", self.dir / "ca.cnf", "-cert", self.dir / f"{issuer}.pem", "-keyfile",
                self.key(self.issuers[issuer]), "-crl_lastupdate", how.get("start", FROM), "-crl_nextupdate", how.get("end", UNTIL),
                *extra, "-out", pem)
        self.take(name, pem, "crl")

    def case(self, leaf: str, others: str, roots: str, lists: str = "", purpose: str = "client", time: int = NOW) -> None:
        """Asks OpenSSL. Of several things that are wrong it names the first."""
        args: list[object] = ["verify", "-attime", time, "-auth_level", 1, "-no-CApath", "-no-CAstore"]
        for option, names in (("-untrusted", others), ("-CAfile", roots), ("-CRLfile", lists)):
            if names:
                together = self.dir / f"all{option}"
                together.write_text("".join((self.dir / f"{n}.pem").read_text(encoding="ascii") for n in names.split(",")),
                                    encoding="ascii")
                args += [option, together]
        if not roots:
            args += ["-no-CAfile"]
        if lists:
            args += ["-crl_check_all"]
        if purpose == "client":
            args += ["-purpose", "sslclient"]
        said = openssl(*args, self.dir / f"{leaf}.pem")
        error = re.search(r"error \d+ at \d+ depth lookup: (.*)", said)
        verdict = error[1] if error else "OK" if said.endswith("OK\n") else "unreadable"
        self.cases.append((leaf, others, roots, lists, purpose, str(time), verdict))


def from_mysql(maker: Maker, data: pathlib.Path) -> None:
    leaves, roots, lists = [], [], []
    for path in sorted(data.glob("*.pem")):
        if "BEGIN CERTIFICATE" in path.read_text(encoding="latin-1"):
            maker.take(path.stem, path)
            leaves.append(path.stem)
            if re.search(r"(^|-)ca($|-|cert)|^cacert|untrusted", path.stem):
                roots.append(path.stem)
    for path in sorted(data.glob("*.crl")):
        maker.take(path.stem, path, "crl")
        lists.append(path.stem)
    for leaf, root in itertools.product(leaves, ["", *roots]):
        for purpose in ("client", "any"):
            maker.case(leaf, "", root, "", purpose)
    for leaf, some in itertools.product((n for n in leaves if n.startswith("crl-")), [*lists, ",".join(lists)]):
        maker.case(leaf, "", "crl-ca-cert", some)
    for leaf in leaves:
        maker.case(leaf, "", ",".join(roots))
        for time in (1400000000, 2200000000):
            maker.case(leaf, "", ",".join(roots), "", "client", time)


def chains(m: Maker) -> None:
    """Root, intermediate, leaf, and what can be wrong with each"""
    m.certificate("root", None, AUTHORITY)
    m.certificate("mid", "root", AUTHORITY)
    m.certificate("leaf", "mid", LEAF)
    for others, roots in (("mid", "root"), ("", "root"), ("", "mid"), ("", "mid,root"), ("mid", ""), ("root,mid", ""), ("mid,root", "mid"),
                          ("leaf,mid", "root"), ("", "leaf"), ("mid", "leaf,root")):
        m.case("leaf", others, roots)
    m.case("root", "", "root")
    m.case("mid", "", "root")
    bad = {"not-ca": "basicConstraints=CA:FALSE", "no-sign": "basicConstraints=critical,CA:TRUE\nkeyUsage=cRLSign", "plain": "",
           "only-usage": "keyUsage=keyCertSign", "version1": None, "length": AUTHORITY.replace("TRUE", "TRUE,pathlen:0"),
           "server": AUTHORITY + "\nextendedKeyUsage=serverAuth", "client": AUTHORITY + "\nextendedKeyUsage=clientAuth",
           "critical": AUTHORITY + "\n1.2.3.4=critical,ASN1:UTF8String:x", "unknown": AUTHORITY + "\n1.2.3.4=ASN1:UTF8String:x",
           "names": AUTHORITY + "\nnameConstraints=critical,permitted;DNS:example.com",
           "every": AUTHORITY + "\nextendedKeyUsage=anyExtendedKeyUsage", "older-type": "nsCertType=sslCA", "older-wrong": "nsCertType=emailCA",
           "negative": "2.5.29.19=critical,DER:30:06:01:01:ff:02:01:ff", "old-type": AUTHORITY + "\nnsCertType=sslCA", "old-wrong": AUTHORITY + "\nnsCertType=server"}
    for name, extensions in bad.items():
        m.certificate(f"mid-{name}", "root", extensions)
        m.certificate(f"under-{name}", f"mid-{name}", LEAF)
        for purpose in ("client", "any"):
            m.case(f"under-{name}", f"mid-{name}", "root", "", purpose)
        # The same as a root of its own
        m.certificate(f"root-{name}", None, extensions)
        m.certificate(f"leaf-{name}", f"root-{name}", LEAF)
        m.case(f"leaf-{name}", "", f"root-{name}")
        m.case(f"root-{name}", "", f"root-{name}")
    # Two authorities below one that allows none, and one that is issued by itself, which does not count
    m.certificate("deep", "mid-length", AUTHORITY)
    m.certificate("under-deep", "deep", LEAF)
    m.case("under-deep", "deep,mid-length", "root")
    m.certificate("again", "mid-length", AUTHORITY, subject="mid-length")
    m.certificate("under-again", "again", LEAF)
    m.case("under-again", "again,mid-length", "root")
    above = "root"
    for i in range(12):
        m.certificate(f"long{i}", above, AUTHORITY)
        above = f"long{i}"
        m.certificate(f"end{i}", above, LEAF)
        if i in (3, 8, 9, 10, 11):
            m.case(f"end{i}", ",".join(f"long{k}" for k in range(i + 1)), "root")
    # Somebody else of the same name
    m.certificate("impostor", None, AUTHORITY, subject="root")
    m.certificate("under-impostor", "impostor", LEAF)
    m.case("under-impostor", "", "root")
    m.case("under-impostor", "impostor", "root")
    m.case("under-impostor", "", "impostor,root")
    m.case("under-impostor", "", "root,impostor")
    bare = "subjectKeyIdentifier=none\nauthorityKeyIdentifier=none\n"
    m.certificate("mute-root", None, bare + AUTHORITY, subject="root")
    m.certificate("mute-impostor", None, bare + AUTHORITY, subject="root")
    m.certificate("under-mute-impostor", "mute-impostor", bare + LEAF)
    m.case("under-mute-impostor", "", "mute-root")
    m.case("under-mute-impostor", "mute-impostor", "mute-root")
    m.case("under-mute-impostor", "", "mute-impostor")


def leaves(m: Maker) -> None:
    """What the certificate of a client may be for, its time, its key, and bytes that were changed"""
    usages = {"server": LEAF + "\nextendedKeyUsage=serverAuth", "client": LEAF + "\nextendedKeyUsage=clientAuth",
              "both": LEAF + "\nextendedKeyUsage=serverAuth,clientAuth", "every": LEAF + "\nextendedKeyUsage=anyExtendedKeyUsage",
              "every-critical": LEAF + "\nextendedKeyUsage=critical,anyExtendedKeyUsage",
              "encipher": "keyUsage=keyEncipherment", "agree": "keyUsage=critical,keyAgreement", "none": "", "ca": AUTHORITY,
              "critical": LEAF + "\n1.2.3.4=critical,ASN1:UTF8String:x", "unknown": LEAF + "\n1.2.3.4=ASN1:UTF8String:x",
              "critical-names": LEAF + "\nsubjectAltName=critical,DNS:a.example.com", "old-client": "nsCertType=client",
              "old-server": "nsCertType=server", "far": LEAF + "\nkeyUsage=decipherOnly", "twice": LEAF + "\nextendedKeyUsage=1.2.3.4",
              "usage-twice": LEAF + "\nextendedKeyUsage=clientAuth\n2.5.29.37=DER:30:0a:06:08:2b:06:01:05:05:07:03:01",
              "no-usage": "2.5.29.15=DER:03:01:00",
              "stranger": LEAF + "\nauthorityKeyIdentifier=none\n2.5.29.35=DER:30:06:80:04:de:ad:be:ef",
              "stranger-number": LEAF + "\nauthorityKeyIdentifier=none\n2.5.29.35=DER:30:04:82:02:7e:57",
              "policies": LEAF + "\ncertificatePolicies=critical,1.2.3.4"}
    for name, extensions in usages.items():
        m.certificate(f"for-{name}", "root", extensions)
        for purpose in ("client", "any"):
            m.case(f"for-{name}", "", "root", "", purpose)
    m.certificate("for-version1", "root", None)
    m.case("for-version1", "", "root")
    m.certificate("timed", "root", LEAF, start="20261231000000Z", end="20270102000000Z")
    m.certificate("timed-mid", "root", AUTHORITY, start="20261231000000Z", end="20270102000000Z")
    m.certificate("under-timed", "timed-mid", LEAF)
    for time in (1798675199, 1798675200, 1798675201, 1798847999, 1798848000, 1798848001):
        m.case("timed", "", "root", "", "client", time)
        m.case("under-timed", "timed-mid", "root", "", "client", time)
    m.certificate("century", "root", LEAF, start="19700101000000Z", end="20991231235959Z")
    m.case("century", "", "root")
    for kind, options in (("RSA", []), ("ED25519", []), ("RSA-PSS", []), ("RSA-1", ["-sha1"])):
        m.certificate(f"root-{kind}", None, AUTHORITY, kind=kind.removesuffix("-1"), options=options)
        m.certificate(f"leaf-{kind}", f"root-{kind}", LEAF, kind=kind.removesuffix("-1"))
        m.case(f"leaf-{kind}", "", f"root-{kind}")
    for digest in ("sha1", "sha384", "sha512"):
        m.certificate(f"with-{digest}", "root-RSA", LEAF, options=[f"-{digest}"])
        m.case(f"with-{digest}", "", "root-RSA")
    good = base64.b64decode(m.files["leaf"])
    for name, at in (("version", 12), ("serial", 15), ("body", 60), ("signature", len(good) - 4)):
        changed = bytearray(good)
        changed[at] ^= 1
        m.put(f"altered-{name}", bytes(changed))
        m.case(f"altered-{name}", "", "mid,root")
    m.put("longer", good + b"\0")
    m.put("shorter", good[:-1])
    m.case("longer", "", "mid,root")
    m.case("shorter", "", "mid,root")


def revocations(m: Maker) -> None:
    m.certificate("taken", "mid", LEAF, serial=77)
    m.certificate("kept", "mid", LEAF, serial=78)
    m.certificate("taken-mid", "root", AUTHORITY, serial=79)
    m.certificate("under-taken-mid", "taken-mid", LEAF)
    m.certificate("no-list", "root", "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign")
    m.certificate("under-no-list", "no-list", LEAF)
    m.revocation("list-root", "root", [79, 200])
    m.revocation("list-mid", "mid", [5, 77])
    m.revocation("list-empty", "mid", [])
    m.revocation("list-taken-mid", "taken-mid", [])
    m.revocation("list-no-list", "no-list", [])
    m.revocation("list-old", "mid", [], end="20261231000000Z")
    m.revocation("list-old-77", "mid", [77], end="20261231000000Z")
    m.revocation("list-new", "mid", [], start="20270102000000Z")
    m.revocation("list-impostor", "impostor", [])
    m.revocation("list-partial", "mid", [], extensions="issuingDistributionPoint=critical,@idp\n[idp]\nonlyuser=TRUE")
    m.revocation("list-unknown", "mid", [], extensions="1.2.3.4=critical,ASN1:UTF8String:x")
    for lists in ("list-root,list-mid", "list-root", "list-mid", "list-root,list-empty", "list-root,list-old", "list-root,list-new",
                  "list-root,list-old-77", "list-impostor,list-mid", "list-root,list-old-77,list-empty", "list-root,list-unknown",
                  "list-root,list-partial", "list-root,list-mid,list-empty", "list-root,list-empty,list-mid"):
        for leaf in ("taken", "kept"):
            m.case(leaf, "mid", "root", lists)
    m.case("under-taken-mid", "taken-mid", "root", "list-root,list-taken-mid")
    m.case("under-no-list", "no-list", "root", "list-root,list-no-list")
    m.case("root", "", "root", "list-root")
    m.case("leaf-version1", "", "root-version1", "list-root")
    altered = bytearray(base64.b64decode(m.files["list-mid"]))
    altered[-4] ^= 1
    m.put("list-altered", bytes(altered), "crl")
    m.case("kept", "mid", "root", "list-root,list-altered")


def main() -> None:
    with tempfile.TemporaryDirectory() as where:
        maker = Maker(pathlib.Path(where))
        from_mysql(maker, pathlib.Path(sys.argv[1]))
        chains(maker)
        leaves(maker)
        revocations(maker)
    lines = [f"file\t{name}\t{text}\n" for name, text in maker.files.items()]
    lines += ["\t".join(("case", *case)) + "\n" for case in maker.cases]
    OUTPUT.write_text("".join(lines), encoding="ascii")


if __name__ == "__main__":
    main()
