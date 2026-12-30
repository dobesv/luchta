import assert from 'node:assert/strict';
import { test } from 'node:test';
import { relativizeSarifUris } from './relativizeSarifUris.ts';

void test('rewrites file:// result and artifact URIs to baseDir-relative paths', () => {
  const sarif = JSON.stringify({
    runs: [
      {
        artifacts: [{ location: { uri: 'file:///repo/pkg/a/src/x.ts' } }],
        results: [
          {
            locations: [
              {
                physicalLocation: {
                  artifactLocation: { uri: 'file:///repo/pkg/a/src/x.ts' },
                },
              },
            ],
          },
        ],
      },
    ],
  });
  const out = JSON.parse(relativizeSarifUris(sarif, '/repo'));
  assert.equal(
    out.runs[0].results[0].locations[0].physicalLocation.artifactLocation.uri,
    'pkg/a/src/x.ts',
  );
  assert.equal(out.runs[0].artifacts[0].location.uri, 'pkg/a/src/x.ts');
});

void test('leaves non-file URIs and empty location lists untouched', () => {
  const sarif = JSON.stringify({
    runs: [
      {
        results: [
          { locations: [] },
          {
            locations: [
              {
                physicalLocation: {
                  artifactLocation: { uri: 'https://example.com/rule' },
                },
              },
            ],
          },
        ],
      },
    ],
  });
  const out = JSON.parse(relativizeSarifUris(sarif, '/repo'));
  assert.equal(
    out.runs[0].results[1].locations[0].physicalLocation.artifactLocation.uri,
    'https://example.com/rule',
  );
});
