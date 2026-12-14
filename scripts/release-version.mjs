#!/usr/bin/env node

import fs from 'node:fs'
import path from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')

function usage() {
  console.error('usage: node scripts/release-version.mjs [--check] <version>')
  process.exit(2)
}

const args = process.argv.slice(2)
const checkOnly = args[0] === '--check'
if (checkOnly) args.shift()
if (args.length !== 1) usage()

const version = args[0]
// Build metadata (+…) is valid semver but not a valid git tag name; releases are plain vX.Y.Z[-prerelease].
if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) {
  console.error(`invalid release version: ${version}`)
  process.exit(2)
}

const files = {
  cargo: path.join(root, 'backend', 'Cargo.toml'),
  package: path.join(root, 'frontend', 'package.json'),
  lock: path.join(root, 'frontend', 'package-lock.json'),
  cargoLock: path.join(root, 'backend', 'Cargo.lock'),
  readme: path.join(root, 'README.md'),
}

function read(file) {
  return fs.readFileSync(file, 'utf8')
}

function replaceOnce(text, pattern, replacement, label) {
  if (!pattern.test(text)) throw new Error(`could not locate ${label}`)
  return text.replace(pattern, replacement)
}

function update() {
  let text = read(files.cargo)
  text = replaceOnce(text, /^(version\s*=\s*")[^"]+(")/m, `$1${version}$2`, 'backend/Cargo.toml version')
  fs.writeFileSync(files.cargo, text)

  text = read(files.package)
  text = replaceOnce(text, /^(\s*"version"\s*:\s*")[^"]+(")/m, `$1${version}$2`, 'frontend/package.json version')
  fs.writeFileSync(files.package, text)

  text = read(files.lock)
  text = replaceOnce(text, /^(\s*"version"\s*:\s*")[^"]+(")/m, `$1${version}$2`, 'package-lock root version')
  text = replaceOnce(text, /("packages"\s*:\s*\{\s*""\s*:\s*\{[\s\S]*?"version"\s*:\s*")[^"]+(")/, `$1${version}$2`, 'package-lock workspace version')
  fs.writeFileSync(files.lock, text)

  text = read(files.cargoLock)
  text = replaceOnce(text, /(\[\[package\]\]\s*\nname\s*=\s*"sepia-gateway"\s*\nversion\s*=\s*")[^"]+(")/, `$1${version}$2`, 'backend/Cargo.lock package version')
  fs.writeFileSync(files.cargoLock, text)

  text = read(files.readme)
  if (!/ghcr\.io\/lingyuins\/sepia:v\d/.test(text) || !/lingyuins\/sepia:\d/.test(text) || !/Sepia\/\d/.test(text)) {
    throw new Error('could not locate README.md version examples')
  }
  const next = text
    .replace(/(ghcr\.io\/lingyuins\/sepia:v)\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?/g, `$1${version}`)
    .replace(/(lingyuins\/sepia:)\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?/g, `$1${version}`)
    .replace(/(Sepia\/)\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?/g, `$1${version}`)
  fs.writeFileSync(files.readme, next)
}

function check() {
  const errors = []
  const cargo = read(files.cargo)
  if (!new RegExp(`^version\\s*=\\s*"${version.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}"`, 'm').test(cargo)) {
    errors.push('backend/Cargo.toml')
  }

  try {
    if (JSON.parse(read(files.package)).version !== version) errors.push('frontend/package.json')
    const lock = JSON.parse(read(files.lock))
    if (lock.version !== version || lock.packages?.['']?.version !== version) errors.push('frontend/package-lock.json')
  } catch (error) {
    errors.push(`frontend package metadata (${error.message})`)
  }

  const cargoLock = read(files.cargoLock)
  const packageVersion = cargoLock.match(/\[\[package\]\]\s*\nname\s*=\s*"sepia-gateway"\s*\nversion\s*=\s*"([^"]+)"/)
  if (!packageVersion || packageVersion[1] !== version) errors.push('backend/Cargo.lock')

  const readme = read(files.readme)
  const examples = [
    ...readme.matchAll(/ghcr\.io\/lingyuins\/sepia:v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)/g),
    ...readme.matchAll(/lingyuins\/sepia:(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)/g),
    ...readme.matchAll(/Sepia\/(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)/g),
  ]
  if (examples.length === 0 || examples.some((match) => match[1] !== version)) errors.push('README.md')

  if (errors.length > 0) {
    console.error(`release version mismatch for ${version}: ${errors.join(', ')}`)
    process.exit(1)
  }

  console.log(`release metadata is synchronized at ${version}`)
}

try {
  if (!checkOnly) update()
  check()
} catch (error) {
  console.error(error.message)
  process.exit(1)
}
