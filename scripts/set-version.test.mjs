import { describe, it, expect } from 'vitest';
import { dateVersion, parseDateArg, setCargoVersion, setJsonVersion } from './set-version.mjs';

describe('date-based version', () => {
    it('maps year/month/day to major/minor/patch', () => {
        expect(dateVersion(new Date(2026, 11, 6))).toBe('1.12.6');
        expect(dateVersion(new Date(2027, 0, 1))).toBe('2.1.1');
        expect(dateVersion(new Date(2030, 9, 31))).toBe('5.10.31');
    });

    it('rejects dates before the scheme starts', () => {
        expect(() => dateVersion(new Date(2025, 5, 1))).toThrow();
    });

    it('parses YYYY-MM-DD in local time', () => {
        expect(dateVersion(parseDateArg('2027-01-01'))).toBe('2.1.1');
        expect(() => parseDateArg('1/1/2027')).toThrow();
    });

    it('only rewrites the [package] version in Cargo.toml', () => {
        const toml = '[package]\nname = "tasaveer"\nversion = "1.0.0"\n\n[dependencies]\nserde = { version = "1" }\n';
        const out = setCargoVersion(toml, '1.12.6');
        expect(out).toContain('version = "1.12.6"');
        expect(out).toContain('serde = { version = "1" }');
    });

    it('updates JSON version and keeps other keys', () => {
        const out = JSON.parse(setJsonVersion('{"name":"x","version":"1.0.0"}', '2.1.1'));
        expect(out).toEqual({ name: 'x', version: '2.1.1' });
    });
});
