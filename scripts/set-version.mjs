#!/usr/bin/env node
// Date-based versioning: MAJOR = years since 2025, MINOR = month, PATCH = day.
//   2026-12-06 -> 1.12.6     2027-01-01 -> 2.1.1
// Writes the version into package.json, src-tauri/tauri.conf.json and
// src-tauri/Cargo.toml so the bundle, `cargo` and npm all agree.
//
// Usage: node scripts/set-version.mjs [YYYY-MM-DD]   (defaults to today, local time)

import { readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

export const EPOCH_YEAR = 2025;

export function dateVersion(date) {
    const major = date.getFullYear() - EPOCH_YEAR;
    if (major < 1) throw new Error(`Date-based versions start in ${EPOCH_YEAR + 1}`);
    return `${major}.${date.getMonth() + 1}.${date.getDate()}`;
}

export function parseDateArg(arg) {
    const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(arg ?? '');
    if (!m) throw new Error(`Expected YYYY-MM-DD, got "${arg}"`);
    return new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
}

/** Replaces the `version = "…"` line inside Cargo.toml's [package] table. */
export function setCargoVersion(toml, version) {
    const pkg = /(\[package\][^[]*?\nversion\s*=\s*")[^"]*(")/;
    if (!pkg.test(toml)) throw new Error('No [package] version in Cargo.toml');
    return toml.replace(pkg, `$1${version}$2`);
}

export function setJsonVersion(text, version) {
    const json = JSON.parse(text);
    json.version = version;
    return JSON.stringify(json, null, 2) + '\n';
}

function main() {
    const root = join(dirname(fileURLToPath(import.meta.url)), '..');
    const date = process.argv[2] ? parseDateArg(process.argv[2]) : new Date();
    const version = dateVersion(date);

    for (const rel of ['package.json', 'src-tauri/tauri.conf.json']) {
        const p = join(root, rel);
        writeFileSync(p, setJsonVersion(readFileSync(p, 'utf8'), version));
    }
    const cargo = join(root, 'src-tauri/Cargo.toml');
    writeFileSync(cargo, setCargoVersion(readFileSync(cargo, 'utf8'), version));

    console.log(`Tasaveer version set to ${version}`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
    main();
}
