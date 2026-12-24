// 将 git tag（如 v1.3.4）同步到 Tauri / npm / Cargo 的版本字段。
// 用法：node scripts/sync-version.mjs v1.3.4
//   不传参数时依次回退读取环境变量 VERSION、GITHUB_REF_NAME。
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

const rawInput = process.argv[2] || process.env.VERSION || process.env.GITHUB_REF_NAME || '';
const version = rawInput.trim().replace(/^v/, '');

// 严格 semver 校验（Tauri 产物文件名与 deb/dmg/msi 元数据均要求合法 semver）
const SEMVER_RE = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;
if (!SEMVER_RE.test(version)) {
  console.error(`[sync-version] 非法版本号: "${rawInput}"，期望形如 v1.2.3 或 1.2.3`);
  process.exit(1);
}

function updateJson(relPath, mutate) {
  const filePath = path.join(rootDir, relPath);
  const raw = fs.readFileSync(filePath, 'utf8');
  const json = JSON.parse(raw);
  mutate(json);
  const trailingNewline = raw.endsWith('\n') ? '\n' : '';
  fs.writeFileSync(filePath, JSON.stringify(json, null, 2) + trailingNewline, 'utf8');
  console.log(`[sync-version] ${relPath} -> ${version}`);
}

// 1. tauri.conf.json 的 version 直接决定产物文件名与包元数据
updateJson('src-tauri/tauri.conf.json', (json) => {
  json.version = version;
});

// 2. 前端 package.json 与 package-lock.json（保持 npm ci 一致性）
updateJson('package.json', (json) => {
  json.version = version;
});
updateJson('package-lock.json', (json) => {
  json.version = version;
  if (json.packages && json.packages['']) {
    json.packages[''].version = version;
  }
});

// 3. src-tauri/package.json（若存在）
const subPkgPath = path.join(rootDir, 'src-tauri/package.json');
if (fs.existsSync(subPkgPath)) {
  updateJson('src-tauri/package.json', (json) => {
    json.version = version;
  });
}

// 4. Cargo.toml [package] version 与 Cargo.lock 对应包版本
const cargoTomlPath = path.join(rootDir, 'src-tauri/Cargo.toml');
const cargoToml = fs.readFileSync(cargoTomlPath, 'utf8');
const updatedToml = cargoToml.replace(
  /(\[package\][\s\S]*?^version\s*=\s*")[^"]*(")/m,
  `$1${version}$2`
);
if (updatedToml === cargoToml && !cargoToml.includes(`version = "${version}"`)) {
  console.error('[sync-version] 未能在 src-tauri/Cargo.toml [package] 中定位 version 字段');
  process.exit(1);
}
fs.writeFileSync(cargoTomlPath, updatedToml, 'utf8');
console.log(`[sync-version] src-tauri/Cargo.toml -> ${version}`);

const cargoLockPath = path.join(rootDir, 'src-tauri/Cargo.lock');
if (fs.existsSync(cargoLockPath)) {
  const cargoLock = fs.readFileSync(cargoLockPath, 'utf8');
  const updatedLock = cargoLock.replace(
    /(\[\[package\]\]\nname = "mini-browser"\nversion = ")[^"]*(")/,
    `$1${version}$2`
  );
  if (updatedLock !== cargoLock) {
    fs.writeFileSync(cargoLockPath, updatedLock, 'utf8');
    console.log(`[sync-version] src-tauri/Cargo.lock -> ${version}`);
  }
}
