import { useCallback, useEffect, useRef, useState } from 'react';
import {
  fetchAllStats,
  fetchProjects,
  fetchSystemStats,
  type Project,
  type ProjectStats,
  type ServiceStats,
} from '../api';
import { useIntervalWhileVisible } from './useIntervalWhileVisible';

export function useHomeData(user: { username: string; is_admin: boolean } | null, refreshKey?: number) {
  const [projects, setProjects] = useState<Project[]>([]);
  const [stats, setStats] = useState<ProjectStats[]>([]);
  const [systemStats, setSystemStats] = useState<ServiceStats[]>([]);
  const [loading, setLoading] = useState(true);

  const loadProjectsAndStats = useCallback(async () => {
    if (!user) return;
    try {
      const [data, statsData] = await Promise.all([fetchProjects(), fetchAllStats()]);
      setProjects(data);
      setStats(statsData);
    } catch (e) {
      console.error('Failed to fetch projects/stats:', e);
    } finally {
      setLoading(false);
    }
  }, [user]);

  const loadSystemStats = useCallback(async () => {
    if (!user) return;
    try {
      setSystemStats(await fetchSystemStats());
    } catch (e) {
      console.error('Failed to fetch system stats:', e);
    }
  }, [user]);

  useIntervalWhileVisible(() => {
    if (user) loadProjectsAndStats();
  }, 5000);

  useIntervalWhileVisible(() => {
    if (user) loadSystemStats();
  }, 12000);

  // Mount load is covered by the interval's immediate fire; this covers refreshKey/user changes.
  const firstRun = useRef(true);
  // biome-ignore lint/correctness/useExhaustiveDependencies: refreshKey is a location-state counter, not a reactive input
  useEffect(() => {
    if (firstRun.current) {
      firstRun.current = false;
      return;
    }
    if (user) {
      loadProjectsAndStats();
      loadSystemStats();
    }
  }, [loadProjectsAndStats, loadSystemStats, user, refreshKey]);

  return { projects, stats, systemStats, loading, loadProjectsAndStats };
}
