//! Cache test for `luchta-tsrs-worker`: the worker adds the package's own
//! `package.json` to the task's inputs, so editing its `imports` reruns the task.

use assert_fs::prelude::*;
use luchta_test_support::cargo_build_bin;
use predicates::prelude::*;

mod common;

use common::{run_luchta, write_task_config_with_named_worker, WorkspaceBuilder};

/// `app`'s manifest, with `#value` mapped to `src/<target>.ts`.
fn manifest(target: &str) -> String {
    format!(
        r##"{{ "name": "app", "type": "module", "imports": {{ "#value": "./src/{target}.ts" }} }}"##
    )
}

#[test]
fn editing_package_imports_misses_the_cache() {
    let temp = assert_fs::TempDir::new().unwrap();
    let worker = cargo_build_bin("luchta-tsrs-worker");
    // No declared `inputs`: everything in the key comes from the worker.
    write_task_config_with_named_worker(
        &temp,
        "tsc",
        &worker,
        r#""types":{"cache":{},"worker":"tsc"}"#,
    );
    WorkspaceBuilder {
        yarn_lock: None,
        task_json: None,
        script_name: None,
        extra_files: &[
            (".gitignore", "dist/\n"),
            ("packages/app/package.json", &manifest("one")),
            (
                "packages/app/tsconfig.json",
                r#"{
  "compilerOptions": {
    "module": "nodenext",
    "target": "es2022",
    "declaration": true,
    "rootDir": "src",
    "outDir": "dist",
    "types": []
  },
  "include": ["src/**/*"]
}"#,
            ),
            (
                "packages/app/src/index.ts",
                "import { value } from \"#value\";\nexport const copy = value;\n",
            ),
            (
                "packages/app/src/one.ts",
                "export const value = \"one\" as const;\n",
            ),
            (
                "packages/app/src/two.ts",
                "export const value = \"two\" as const;\n",
            ),
        ],
    }
    .build(&temp);
    let declaration = temp.child("packages/app/dist/index.d.ts");
    // The run summary counts cache hits after this symbol.
    let hit = predicate::str::contains("⏩ 1");

    run_luchta(&temp, "types")
        .success()
        .stdout(hit.clone().not());
    declaration.assert(predicate::str::contains("\"one\""));

    run_luchta(&temp, "types").success().stdout(hit.clone());

    temp.child("packages/app/package.json")
        .write_str(&manifest("two"))
        .unwrap();
    run_luchta(&temp, "types").success().stdout(hit.not());
    declaration.assert(predicate::str::contains("\"two\""));
}

#[test]
fn an_included_sibling_package_is_tracked() {
    let temp = assert_fs::TempDir::new().unwrap();
    let worker = cargo_build_bin("luchta-tsrs-worker");
    write_task_config_with_named_worker(
        &temp,
        "tsc",
        &worker,
        r#""app#types":{"cache":{},"worker":"tsc"}"#,
    );
    WorkspaceBuilder {
        yarn_lock: None,
        task_json: None,
        script_name: None,
        extra_files: &[
            ("packages/app/package.json", r#"{ "name": "app" }"#),
            ("packages/shared/package.json", r#"{ "name": "shared" }"#),
            (
                "packages/app/tsconfig.json",
                r#"{
  "compilerOptions": { "noEmit": true, "types": [] },
  "include": ["src/**/*", "../shared/types/**/*"]
}"#,
            ),
            ("packages/app/src/index.ts", "export const a = 1;\n"),
            ("packages/shared/types/b.ts", "export const b = 1;\n"),
        ],
    }
    .build(&temp);
    let hit = predicate::str::contains("⏩ 1");

    run_luchta(&temp, "types")
        .success()
        .stdout(hit.clone().not());
    run_luchta(&temp, "types").success().stdout(hit.clone());

    temp.child("packages/shared/types/b.ts")
        .write_str("export const b = 2;\n")
        .unwrap();
    run_luchta(&temp, "types").success().stdout(hit.not());
}
