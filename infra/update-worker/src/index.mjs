import {
  DEFAULT_WORKER_CONFIG,
  compareSemver,
  createUpdateWorker,
  normalizeWorkerConfig,
  parseSemver,
  renderInstallPs1 as renderInstallPs1WithConfig,
  renderInstallSh as renderInstallShWithConfig,
  sanitizeCountry,
  sanitizeField,
  selectLatestCandidate,
  validateDownloadPath,
} from "./core.mjs";

export {
  DEFAULT_WORKER_CONFIG,
  compareSemver,
  createUpdateWorker,
  normalizeWorkerConfig,
  parseSemver,
  sanitizeCountry,
  sanitizeField,
  selectLatestCandidate,
  validateDownloadPath,
};

export function renderInstallSh(origin, githubRepo) {
  return renderInstallShWithConfig(origin, githubRepo, DEFAULT_WORKER_CONFIG);
}

export function renderInstallPs1(origin, githubRepo) {
  return renderInstallPs1WithConfig(origin, githubRepo, DEFAULT_WORKER_CONFIG);
}

export default createUpdateWorker(DEFAULT_WORKER_CONFIG);
