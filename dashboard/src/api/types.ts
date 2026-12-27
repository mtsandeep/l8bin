// ── Shared Types ──────────────────────────────────────────────────────────────

export const ProjectStatus = {
  Pending: 'pending',
  Running: 'running',
  Stopped: 'stopped',
  Starting: 'starting',
  Deploying: 'deploying',
  Importing: 'importing',
  Stopping: 'stopping',
  Migrating: 'migrating',
  Exporting: 'exporting',
  Error: 'error',
  Degraded: 'degraded',
  Unconfigured: 'unconfigured',
  Waking: 'waking',
  Completed: 'completed',
} as const;
export type ProjectStatus = (typeof ProjectStatus)[keyof typeof ProjectStatus];

export const NodeStatus = {
  Online: 'online',
  Offline: 'offline',
  PendingSetup: 'pending_setup',
  Decommissioned: 'decommissioned',
} as const;
export type NodeStatus = (typeof NodeStatus)[keyof typeof NodeStatus];

export const DeployType = { Image: 'image', Compose: 'compose' } as const;
export type DeployType = (typeof DeployType)[keyof typeof DeployType];

export const RoutingMode = { MasterProxy: 'master_proxy', CloudflareDns: 'cloudflare_dns' } as const;
export type RoutingMode = (typeof RoutingMode)[keyof typeof RoutingMode];

export const RouteType = { Path: 'path', Alias: 'alias' } as const;
export type RouteType = (typeof RouteType)[keyof typeof RouteType];
