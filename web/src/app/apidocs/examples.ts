// The code examples of the API docs: one request, written out in curl, Go, Rust and PHP.
//
// Every example is complete: copied as it is, with the key filled in, it runs. Without a key it
// reads MSGPROXY_KEY from the environment.

export type Lang = "curl" | "go" | "rust" | "php";

export const LANGS: { id: Lang; label: string }[] = [
  { id: "curl", label: "curl" },
  { id: "go", label: "Go" },
  { id: "rust", label: "Rust" },
  { id: "php", label: "PHP" },
];

export type Method = "GET" | "POST" | "PUT" | "DELETE";

/** A JSON value, as a request body. */
export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

export interface Request {
  method: Method;
  /** From /v1, with any query string. */
  path: string;
  /** Headers besides Authorization and Content-Type. */
  headers?: [string, string][];
  body?: Json;
}

/** What goes where the key is: the key itself (or its masked form, for the screen), or nothing. */
export type KeyText = string | null;

const ENV = "MSGPROXY_KEY";

export function example(lang: Lang, base: string, req: Request, key: KeyText): string {
  const url = `${base.replace(/\/+$/, "")}${req.path}`;
  switch (lang) {
    case "curl":
      return curl(url, req, key);
    case "go":
      return go(url, req, key);
    case "rust":
      return rust(url, req, key);
    case "php":
      return php(url, req, key);
  }
}

// ---- curl ----------------------------------------------------------------------------------------

function shellSingle(s: string) {
  return `'${s.replace(/'/g, `'\\''`)}'`;
}

function curl(url: string, req: Request, key: KeyText) {
  const lines = [`curl -sS${req.method === "GET" ? "" : ` -X ${req.method}`} "${url}"`];
  lines.push(`  -H "Authorization: Bearer ${key ?? `$${ENV}`}"`);
  if (req.body !== undefined) lines.push(`  -H "Content-Type: application/json"`);
  for (const [name, value] of req.headers ?? []) lines.push(`  -H ${shellSingle(`${name}: ${value}`)}`);
  if (req.body !== undefined) lines.push(`  -d ${shellSingle(JSON.stringify(req.body, null, 2))}`);
  return lines.join(" \\\n");
}

// ---- Go ------------------------------------------------------------------------------------------

function goString(s: string) {
  return JSON.stringify(s);
}

function go(url: string, req: Request, key: KeyText) {
  const hasBody = req.body !== undefined;
  const imports = ["fmt", "io", "net/http", ...(key === null ? ["os"] : []), ...(hasBody ? ["strings"] : [])].sort();
  const keyExpr = key === null ? `os.Getenv(${goString(ENV)})` : goString(key);
  const out = [
    "package main",
    "",
    "import (",
    ...imports.map((i) => `\t${goString(i)}`),
    ")",
    "",
    "func main() {",
  ];
  if (hasBody) {
    // A raw string keeps the JSON readable; JSON never needs a backquote, but escape one anyway.
    const json = JSON.stringify(req.body, null, 2);
    out.push(json.includes("`") ? `\tbody := strings.NewReader(${goString(json)})` : `\tbody := strings.NewReader(\`${json}\`)`);
  }
  out.push(
    `\treq, err := http.NewRequest(${goString(req.method)}, ${goString(url)}, ${hasBody ? "body" : "nil"})`,
    "\tif err != nil {",
    "\t\tpanic(err)",
    "\t}",
    `\treq.Header.Set("Authorization", "Bearer "+${keyExpr})`,
  );
  if (hasBody) out.push(`\treq.Header.Set("Content-Type", "application/json")`);
  for (const [name, value] of req.headers ?? []) out.push(`\treq.Header.Set(${goString(name)}, ${goString(value)})`);
  out.push(
    "\tresp, err := http.DefaultClient.Do(req)",
    "\tif err != nil {",
    "\t\tpanic(err)",
    "\t}",
    "\tdefer resp.Body.Close()",
    "\tanswer, _ := io.ReadAll(resp.Body)",
    "\tfmt.Println(resp.Status)",
    "\tfmt.Println(string(answer))",
    "}",
  );
  return out.join("\n");
}

// ---- Rust ----------------------------------------------------------------------------------------

function rustString(s: string) {
  return JSON.stringify(s);
}

function indent(text: string, by: string) {
  return text
    .split("\n")
    .map((l, i) => (i === 0 ? l : by + l))
    .join("\n");
}

const RUST_CALL: Record<Method, string> = { GET: "get", POST: "post", PUT: "put", DELETE: "delete" };

function rust(url: string, req: Request, key: KeyText) {
  const hasBody = req.body !== undefined;
  const deps = [`reqwest = { version = "0.13", features = ["blocking", "json"] }`];
  if (hasBody) deps.push(`serde_json = "1"`);
  const out = deps.map((d) => `// Cargo.toml: ${d}`);
  if (hasBody) out.push("use serde_json::json;");
  out.push(
    "",
    "fn main() -> Result<(), Box<dyn std::error::Error>> {",
    key === null ? `    let key = std::env::var(${rustString(ENV)})?;` : `    let key = ${rustString(key)};`,
    "    let resp = reqwest::blocking::Client::new()",
    `        .${RUST_CALL[req.method]}(${rustString(url)})`,
    "        .bearer_auth(key)",
  );
  for (const [name, value] of req.headers ?? []) out.push(`        .header(${rustString(name)}, ${rustString(value)})`);
  // json! takes JSON as it is.
  if (hasBody) out.push(`        .json(&json!(${indent(JSON.stringify(req.body, null, 4), "        ")}))`);
  out.push(
    "        .send()?;",
    `    println!("{}", resp.status());`,
    `    println!("{}", resp.text()?);`,
    "    Ok(())",
    "}",
  );
  return out.join("\n");
}

// ---- PHP -----------------------------------------------------------------------------------------

function phpString(s: string) {
  return `'${s.replace(/\\/g, "\\\\").replace(/'/g, "\\'")}'`;
}

/** A JSON value as a PHP literal that json_encode turns back into the same JSON. */
export function phpValue(v: Json, pad = ""): string {
  const inner = `${pad}    `;
  if (v === null) return "null";
  if (typeof v === "boolean") return v ? "true" : "false";
  if (typeof v === "number") return String(v);
  if (typeof v === "string") return phpString(v);
  if (Array.isArray(v)) {
    if (v.length === 0) return "[]";
    return `[\n${v.map((x) => `${inner}${phpValue(x, inner)},`).join("\n")}\n${pad}]`;
  }
  const entries = Object.entries(v);
  if (entries.length === 0) return "new \\stdClass()";
  return `[\n${entries.map(([k, x]) => `${inner}${phpString(k)} => ${phpValue(x, inner)},`).join("\n")}\n${pad}]`;
}

function php(url: string, req: Request, key: KeyText) {
  const hasBody = req.body !== undefined;
  const headers = [`'Authorization: Bearer ' . $key`];
  if (hasBody) headers.push(phpString("Content-Type: application/json"));
  for (const [name, value] of req.headers ?? []) headers.push(phpString(`${name}: ${value}`));
  const out = [
    "<?php",
    key === null ? `$key = getenv(${phpString(ENV)});` : `$key = ${phpString(key)};`,
    "",
    `$ch = curl_init(${phpString(url)});`,
    "curl_setopt_array($ch, [",
    `    CURLOPT_CUSTOMREQUEST => ${phpString(req.method)},`,
    "    CURLOPT_RETURNTRANSFER => true,",
    "    CURLOPT_HTTPHEADER => [",
    ...headers.map((h) => `        ${h},`),
    "    ],",
  ];
  if (hasBody) {
    out.push(`    CURLOPT_POSTFIELDS => json_encode(${phpValue(req.body!, "    ")}, JSON_UNESCAPED_UNICODE),`);
  }
  out.push(
    "]);",
    "$answer = curl_exec($ch);",
    "if ($answer === false) {",
    "    exit(curl_error($ch) . PHP_EOL);",
    "}",
    "echo curl_getinfo($ch, CURLINFO_RESPONSE_CODE), PHP_EOL, $answer, PHP_EOL;",
  );
  return out.join("\n");
}

// ---- Verifying a webhook's signature -------------------------------------------------------------

/** Code that checks X-Msgproxy-Signature on a delivery, in each language ("curl": the shell). */
export function verifyExample(lang: Lang): string {
  switch (lang) {
    case "curl":
      return [
        "# body.json: the request body exactly as received; TS: its X-Msgproxy-Timestamp header.",
        "# The output must equal the X-Msgproxy-Signature header.",
        `printf '%s.' "$TS" | cat - body.json \\`,
        `  | openssl dgst -sha256 -hmac "$MSGPROXY_WEBHOOK_SECRET" \\`,
        `  | sed 's/^.* /sha256=/'`,
      ].join("\n");
    case "go":
      return `package webhook

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"strconv"
	"time"
)

// Verify checks a delivery: timestamp and signature are its X-Msgproxy-Timestamp and
// X-Msgproxy-Signature headers, body the request body exactly as received.
func Verify(secret, timestamp, signature string, body []byte) bool {
	ts, err := strconv.ParseInt(timestamp, 10, 64)
	if err != nil {
		return false
	}
	if age := time.Now().Unix() - ts; age > 300 || age < -300 {
		return false // refuse old requests presented again
	}
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write([]byte(timestamp + "."))
	mac.Write(body)
	expected := "sha256=" + hex.EncodeToString(mac.Sum(nil))
	return hmac.Equal([]byte(expected), []byte(signature))
}`;
    case "rust":
      return `// Cargo.toml: hmac = "0.13", sha2 = "0.11", hex = "0.4"
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

/// Checks a delivery: \`timestamp\` and \`signature\` are its X-Msgproxy-Timestamp and
/// X-Msgproxy-Signature headers, \`body\` the request body exactly as received.
pub fn verify(secret: &str, timestamp: &str, signature: &str, body: &[u8]) -> bool {
    let Ok(ts) = timestamp.parse::<i64>() else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    if (now - ts).abs() > 300 {
        return false; // refuse old requests presented again
    }
    let Some(Ok(expected)) = signature.strip_prefix("sha256=").map(hex::decode) else {
        return false;
    };
    let Ok(mut mac) = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}`;
    case "php":
      return `<?php
// Checks a delivery: $timestamp and $signature are its X-Msgproxy-Timestamp and
// X-Msgproxy-Signature headers, $body the request body exactly as received.
function verify(string $secret, string $timestamp, string $signature, string $body): bool
{
    if (!ctype_digit($timestamp) || abs(time() - (int) $timestamp) > 300) {
        return false; // refuse old requests presented again
    }
    $expected = 'sha256=' . hash_hmac('sha256', $timestamp . '.' . $body, $secret);
    return hash_equals($expected, $signature);
}

$body = file_get_contents('php://input');
if (!verify(
    getenv('MSGPROXY_WEBHOOK_SECRET'),
    $_SERVER['HTTP_X_MSGPROXY_TIMESTAMP'] ?? '',
    $_SERVER['HTTP_X_MSGPROXY_SIGNATURE'] ?? '',
    $body,
)) {
    http_response_code(401);
    exit;
}
// Ignore an X-Msgproxy-Event-Id you have processed before, then:
$event = json_decode($body, true);
http_response_code(204);`;
  }
}
