// Written to its own destination file: the coverage of one source can be longer
// than the lines the worker reads from a child's stdout.
const reporterSource = `
export default async function* report(source) {
  for await (const event of source) {
    if (event.type === 'test:coverage') {
      yield JSON.stringify(event.data.summary.files);
    }
  }
}
`;

/** The reporter as a `--test-reporter` value. */
export const nodeCoverageReporter = `data:text/javascript,${encodeURIComponent(reporterSource)}`;
