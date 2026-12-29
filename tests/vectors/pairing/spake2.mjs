
// SPAKE2 (RFC 9382) for OceanMail pairing: a reference for Station 782 and
// Desktop 357, written from the RFC, independently of the Station's Rust.
// Not constant time (BigInt); a pairing code is single use and lives 5 minutes.
// `node spake2.mjs` checks the parts and prints the vectors as JSON.
import { createHash, createHmac, hkdfSync, createPrivateKey, createPublicKey } from "node:crypto";

const sha256 = (b) => createHash("sha256").update(b).digest();
const sha512 = (b) => createHash("sha512").update(b).digest();
const hex = (b) => Buffer.from(b).toString("hex");
const bytes = (h) => Buffer.from(h, "hex");
const text = (s) => Buffer.from(s, "utf8");
const mod = (a, m) => ((a % m) + m) % m;
const be = (n) => bytes(n.toString(16).padStart(64, "0"));
const le = (n) => Buffer.from(be(n)).reverse();
const fromLe = (b) => BigInt("0x" + hex(Buffer.from(b).reverse()));
function pow(b, e, m) { let r = 1n; b = mod(b, m); while (e > 0n) { if (e & 1n) r = r * b % m; b = b * b % m; e >>= 1n; } return r; }
const inv = (a, m) => pow(a, m - 2n, m);
function times(g, k, p) { let r = g.zero; while (k > 0n) { if (k & 1n) r = g.add(r, p); p = g.add(p, p); k >>= 1n; } return r; }

// ---- edwards25519 (RFC 8032), affine
const P = 2n ** 255n - 19n;
const D = mod(-121665n * inv(121666n, P), P);
const ed = {
  order: 2n ** 252n + 27742317777372353535851937790883648493n, h: 8n, zero: [0n, 1n],
  add([x1, y1], [x2, y2]) {
    const t = D * x1 % P * x2 % P * y1 % P * y2 % P;
    return [mod((x1 * y2 + x2 * y1) * inv(1n + t, P), P), mod((y1 * y2 + x1 * x2) * inv(mod(1n - t, P), P), P)];
  },
  neg: ([x, y]) => [mod(-x, P), y],
  encode([x, y]) { const b = le(y); if (x & 1n) b[31] |= 0x80; return b; },
  /** Refuses what RFC 8032 refuses, and every point outside the prime-order group. */
  decode(b) {
    if (b.length !== 32) throw new Error("length");
    const c = Buffer.from(b), sign = BigInt(c[31] >> 7);
    c[31] &= 0x7f;
    const y = fromLe(c);
    if (y >= P) throw new Error("not canonical");
    const u = mod(y * y - 1n, P), v = mod(D * y * y + 1n, P), x2 = u * inv(v, P) % P;
    let x = pow(x2, (P + 3n) / 8n, P);
    if (mod(x * x - x2, P) !== 0n) x = x * pow(2n, (P - 1n) / 4n, P) % P;
    if (mod(x * x - x2, P) !== 0n) throw new Error("not on the curve");
    if (x === 0n && sign) throw new Error("not canonical");
    if ((x & 1n) !== sign) x = P - x;
    const pt = [x, y];
    if (pt[0] === 0n || times(ed, ed.order, pt)[0] !== 0n || times(ed, ed.order, pt)[1] !== 1n) throw new Error("not in the group");
    return pt;
  },
};
ed.G = ed.decode(bytes("5866666666666666666666666666666666666666666666666666666666666666"));
ed.M = ed.decode(bytes("d048032c6ea0b6d697ddc2e86bda85a33adac920f1bf18e1b0c6d166a5cecdaf"));
ed.N = ed.decode(bytes("d3bfb518f44f3430f29d0c92af503865a1ed3281dc69b35dd868ba85f886c4ab"));

// ---- P-256, only to check the shared parts against the RFC's own vectors
const Q = 2n ** 256n - 2n ** 224n + 2n ** 192n + 2n ** 96n - 1n;
const B256 = 0x5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604bn;
const p256 = {
  order: 0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551n, h: 1n, zero: null,
  add(a, b) {
    if (!a) return b; if (!b) return a;
    if (a[0] === b[0] && mod(a[1] + b[1], Q) === 0n) return null;
    const l = a[0] === b[0] ? 3n * (a[0] * a[0] - 1n) * inv(2n * a[1], Q) : (b[1] - a[1]) * inv(mod(b[0] - a[0], Q), Q);
    const x = mod(l * l - a[0] - b[0], Q);
    return [x, mod(l * (a[0] - x) - a[1], Q)];
  },
  neg: ([x, y]) => [x, mod(-y, Q)],
  encode: ([x, y]) => Buffer.concat([Buffer.from([4]), be(x), be(y)]),
  decode(b) {
    const x = BigInt("0x" + hex(b.subarray(1, 33)));
    if (b[0] === 4) return [x, BigInt("0x" + hex(b.subarray(33)))];
    const y = pow(mod(x ** 3n - 3n * x + B256, Q), (Q + 1n) / 4n, Q);
    return [x, (y & 1n) === BigInt(b[0] & 1) ? y : Q - y];
  },
};
p256.G = [0x6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296n, 0x4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5n];
p256.M = p256.decode(bytes("02886e2f97ace46e55ba9dd7242579f2993b64e16ef3dcab95afd497333d8fa12f"));
p256.N = p256.decode(bytes("03d8bbd6c639c62937b04d997f38c3770719c629d7014d49a24b4f98baa1292b49"));

// ---- SPAKE2, sections 3.3 and 4
const lv = (b) => { const n = Buffer.alloc(8); n.writeBigUInt64LE(BigInt(b.length)); return Buffer.concat([n, b]); };
const share = (g, secret, w, point) => g.encode(g.add(times(g, secret, g.G), times(g, w, point)));
const shared = (g, secret, w, peer, point) => g.encode(times(g, g.h * secret, g.add(g.decode(peer), g.neg(times(g, w, point)))));
function schedule({ A, B, pA, pB, K, w, aad }) {
  const TT = Buffer.concat([A, B, pA, pB, K, be(w)].map(lv));
  const hash = sha256(TT), Ke = hash.subarray(0, 16), Ka = hash.subarray(16);
  const kc = Buffer.from(hkdfSync("sha256", Ka, Buffer.alloc(0), Buffer.concat([text("ConfirmationKeys"), aad]), 32));
  const KcA = kc.subarray(0, 16), KcB = kc.subarray(16);
  const mac = (k) => createHmac("sha256", k).update(TT).digest();
  return { TT, Ke, Ka, KcA, KcB, cA: mac(KcA), cB: mac(KcB) };
}

// ---- What OceanMail puts in
const normal = (code) => code.toUpperCase().replace(/[\s-]/g, ""); // as `normalize_code` in the Station
const codeScalar = (code) => mod(BigInt("0x" + hex(sha512(Buffer.concat([text("oceanmail-pairing-1\0"), text(normal(code))])))), ed.order);
const pairingAad = (pairingId, label) => Buffer.concat([text("oceanmail-pairing-1"), text(pairingId), text(label)].map(lv));

// ---- Checks
const same = (what, a, b) => { if (a !== b) throw new Error(what + ": " + a + " != " + b); };
{ // RFC 9382 appendix B, first vector
  const w = 0x2ee57912099d31560b3a44b1184b9b4866e904c49d12ac5042c97dca461b1a5fn;
  const x = 0x43dd0fd7215bdcb482879fca3220c6a968e66d70b1356cac18bb26c84a78d729n;
  const y = 0xdcb60106f276b02606d8ef0a328c02e4b629f84f89786af5befb0bc75b6e66ben;
  const pA = share(p256, x, w, p256.M), pB = share(p256, y, w, p256.N);
  same("pA", hex(pA), "04a56fa807caaa53a4d28dbb9853b9815c61a411118a6fe516a8798434751470f9010153ac33d0d5f2047ffdb1a3e42c9b4e6be662766e1eeb4116988ede5f912c");
  same("pB", hex(pB), "0406557e482bd03097ad0cbaa5df82115460d951e3451962f1eaf4367a420676d09857ccbc522686c83d1852abfa8ed6e4a1155cf8f1543ceca528afb591a1e0b7");
  const K = shared(p256, x, w, pB, p256.N);
  same("K", hex(K), hex(shared(p256, y, w, pA, p256.M)));
  same("K", hex(K), "0412af7e89717850671913e6b469ace67bd90a4df8ce45c2af19010175e37eed69f75897996d539356e2fa6a406d528501f907e04d97515fbe83db277b715d3325");
  const s = schedule({ A: text("server"), B: text("client"), pA, pB, K, w, aad: Buffer.alloc(0) });
  same("Ke", hex(s.Ke), "0e0672dc86f8e45565d338b0540abe69");
  same("Ka", hex(s.Ka), "15bdf72e2b35b5c9e5663168e960a91b");
  same("KcA", hex(s.KcA), "00c12546835755c86d8c0db7851ae86f");
  same("KcB", hex(s.KcB), "a9fa3406c3b781b93d804485430ca27a");
  same("cA", hex(s.cA), "58ad4aa88e0b60d5061eb6b5dd93e80d9c4f00d127c65b3b35b1b5281fee38f0");
  same("cB", hex(s.cB), "d3e2e547f1ae04f2dbdbf0fc4b79f8ecff2dff314b5d32fe9fcef2fb26dc459b");
}
{ // the edwards25519 arithmetic against OpenSSL's Ed25519 public keys
  for (let i = 0; i < 20; i++) {
    const seed = sha256(text("seed " + i)), d = sha512(seed).subarray(0, 32);
    d[0] &= 248; d[31] &= 127; d[31] |= 64;
    const key = createPrivateKey({ key: Buffer.concat([bytes("302e020100300506032b657004220420"), seed]), format: "der", type: "pkcs8" });
    same("public key", hex(ed.encode(times(ed, fromLe(d), ed.G))), hex(createPublicKey(key).export({ format: "der", type: "spki" }).subarray(12)));
  }
}

// ---- Vectors
const refused = ["0100000000000000000000000000000000000000000000000000000000000000", // the neutral element
  "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f", // order 2
  "0000000000000000000000000000000000000000000000000000000000000000", // order 4
  "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a", // order 8
  "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f", // y = p + 1, not canonical
  hex(ed.encode(ed.add(ed.G, [0n, P - 1n]))), // the base point plus a point of order 2
  "0200000000000000000000000000000000000000000000000000000000000000"]; // not on the curve
for (const p of refused) { let ok = false; try { ed.decode(bytes(p)); ok = true; } catch { /* as it should */ } if (ok) throw new Error("accepted " + p); }

function vector(name, { code, stationCode = code, deviceKey, ca, stationCa = ca, pairingId, label, n }) {
  const x = mod(BigInt("0x" + hex(sha512(text("x" + n)))), ed.order), y = mod(BigInt("0x" + hex(sha512(text("y" + n)))), ed.order);
  const w = codeScalar(code), ws = codeScalar(stationCode), aad = pairingAad(pairingId, label);
  const pA = share(ed, x, w, ed.M), pB = share(ed, y, ws, ed.N);
  const Kd = shared(ed, x, w, pB, ed.N), Ks = shared(ed, y, ws, pA, ed.M);
  const dev = schedule({ A: bytes(deviceKey), B: bytes(ca), pA, pB, K: Kd, w, aad });
  const sta = schedule({ A: bytes(deviceKey), B: bytes(stationCa), pA, pB, K: Ks, w: ws, aad });
  const side = (s, K, w, secret, B) => ({ secret_scalar_le: hex(le(secret)), w_be: hex(be(w)), ca_sha256: B, K: hex(K), TT: hex(s.TT), Ke: hex(s.Ke), Ka: hex(s.Ka), KcA: hex(s.KcA), KcB: hex(s.KcB), cA: hex(s.cA), cB: hex(s.cB) });
  const agree = hex(dev.cA) === hex(sta.cA) && hex(dev.cB) === hex(sta.cB);
  same(name, agree, code === stationCode && ca === stationCa);
  return { name, pairs: agree, code_typed: code, code_shown: stationCode, device_public_key: deviceKey, pairing_id: pairingId, label, aad: hex(aad), pA: hex(pA), pB: hex(pB), device: side(dev, Kd, w, x, ca), station: side(sta, Ks, ws, y, stationCa) };
}
const base = { code: "7K3QW-9XH2M", deviceKey: hex(sha256(text("device"))), ca: hex(sha256(text("station ca"))), pairingId: "0f8fad5b-d9cb-469f-a165-70867728950e", label: "Nav computer" };
console.log(JSON.stringify({
  suite: "SPAKE2-edwards25519-SHA256-HKDF-HMAC", method: "RFC 9382; see the pairing notes on station 782",
  vectors: [
    vector("the right code", { ...base, n: 1 }),
    vector("typed in lower case, no dash, a label that is not ASCII", { ...base, code: "7k3qw9xh2m", stationCode: "7k3qw9xh2m", label: "Kapit\u00e4n \u26f5", n: 2 }),
    vector("a wrong code", { ...base, stationCode: "7K3QW-9XH2N", n: 3 }),
    vector("a relay: the device sees another CA", { ...base, ca: hex(sha256(text("fake station ca"))), stationCa: base.ca, n: 4 }),
  ],
  refused_points: refused,
}, null, 1));
