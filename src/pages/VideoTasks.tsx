import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  AlertTriangle, BookOpen, CheckCircle2, ChevronRight,
  ClipboardCheck, Clock3, ExternalLink, FileText, Folder, FolderOpen, Gauge, GraduationCap,
  Loader2, Pause, Play, Presentation, RefreshCw, ShieldCheck, SkipForward, Trash2,
  Undo2, Video, Volume2, VolumeX,
} from 'lucide-react';

type Provider = 'ulearn' | 'merchant';
type CourseKind = 'video' | 'exam' | 'slides' | 'material' | 'survey' | 'offline' | 'collection';
type CourseStatus = 'completed' | 'pending' | 'opening' | 'playing' | 'verifying' | 'manual' | 'attention' | 'paused' | 'skipped';

interface VideoTaskSettings {
  speed: number;
  muted: boolean;
  crossSiteParallel: boolean;
  autoPlaySlides: boolean;
  running: boolean;
}

interface SourceStatus {
  provider: Provider;
  name: string;
  homeUrl: string;
  windowOpen: boolean;
  currentUrl: string | null;
  blockedReason?: string | null;
}

interface QueuePreview {
  provider: Provider;
  topicId: string;
  topicTitle: string;
  courseId: string;
  title: string;
  paused: boolean;
}

interface CourseItem {
  id: string;
  parentId?: string | null;
  title: string;
  url: string;
  sectionTitle: string;
  kind: CourseKind;
  isFolder?: boolean;
  durationSeconds: number;
  progress: number;
  status: CourseStatus;
  lastError: string | null;
  children?: CourseItem[];
}

interface ExpandCourseResult {
  expanded: boolean;
  childCount: number;
}

interface TopicItem {
  id: string;
  provider: Provider;
  title: string;
  url: string;
  progress: number;
  totalCount: number;
  completedCount: number;
  lastSyncedAt: number;
  courses: CourseItem[];
}

interface QueueStats {
  total: number;
  completed: number;
  pending: number;
  paused: number;
  skipped: number;
  running: number;
  manual: number;
  attention: number;
}

interface VideoTaskDashboard {
  settings: VideoTaskSettings;
  sources: SourceStatus[];
  topics: TopicItem[];
  stats: QueueStats;
  nextCourses: QueuePreview[];
}

interface ImportSummary {
  topicId: string;
  topicTitle: string;
  imported: number;
  completed: number;
  manual: number;
}

const EMPTY_DASHBOARD: VideoTaskDashboard = {
  settings: { speed: 2, muted: true, crossSiteParallel: false, autoPlaySlides: true, running: false },
  sources: [],
  topics: [],
  stats: { total: 0, completed: 0, pending: 0, paused: 0, skipped: 0, running: 0, manual: 0, attention: 0 },
  nextCourses: [],
};

const STATUS_META: Record<CourseStatus, { label: string; classes: string }> = {
  completed: { label: '已完成', classes: 'text-emerald-400 bg-emerald-500/10 border-emerald-500/25' },
  pending: { label: '待播放', classes: 'text-sky-400 bg-sky-500/10 border-sky-500/25' },
  opening: { label: '正在打开', classes: 'text-sky-400 bg-sky-500/10 border-sky-500/25' },
  playing: { label: '正在播放', classes: 'text-indigo-400 bg-indigo-500/10 border-indigo-500/25' },
  verifying: { label: '完成核验中', classes: 'text-amber-400 bg-amber-500/10 border-amber-500/25' },
  paused: { label: '已暂停', classes: 'text-amber-400 bg-amber-500/10 border-amber-500/25' },
  skipped: { label: '已跳过', classes: 'text-slate-400 bg-slate-500/10 border-slate-500/25' },
  manual: { label: '需本人处理', classes: 'text-orange-400 bg-orange-500/10 border-orange-500/25' },
  attention: { label: '需要处理', classes: 'text-rose-400 bg-rose-500/10 border-rose-500/25' },
};

const KIND_META: Record<CourseKind, { label: string; icon: typeof Video; classes: string; badgeClasses: string }> = {
  video: {
    label: '课程视频',
    icon: Video,
    classes: 'text-indigo-400 bg-indigo-500/10 border-indigo-500/25',
    badgeClasses: 'text-indigo-400 bg-indigo-500/10 border-indigo-500/25',
  },
  slides: {
    label: 'PPT 课件',
    icon: Presentation,
    classes: 'text-amber-400 bg-amber-500/10 border-amber-500/25',
    badgeClasses: 'text-amber-400 bg-amber-500/10 border-amber-500/25',
  },
  material: {
    label: '文档资料',
    icon: FileText,
    classes: 'text-emerald-400 bg-emerald-500/10 border-emerald-500/25',
    badgeClasses: 'text-emerald-400 bg-emerald-500/10 border-emerald-500/25',
  },
  survey: {
    label: '问卷',
    icon: ClipboardCheck,
    classes: 'text-orange-400 bg-orange-500/10 border-orange-500/25',
    badgeClasses: 'text-orange-400 bg-orange-500/10 border-orange-500/25',
  },
  offline: {
    label: '线下课',
    icon: GraduationCap,
    classes: 'text-slate-400 bg-slate-500/10 border-slate-500/25',
    badgeClasses: 'text-slate-400 bg-slate-500/10 border-slate-500/25',
  },
  exam: {
    label: '课程考试',
    icon: ClipboardCheck,
    classes: 'text-rose-400 bg-rose-500/10 border-rose-500/25',
    badgeClasses: 'text-rose-400 bg-rose-500/10 border-rose-500/25',
  },
  collection: {
    label: '课程目录',
    icon: Folder,
    classes: 'text-cyan-400 bg-cyan-500/10 border-cyan-500/25',
    badgeClasses: 'text-cyan-400 bg-cyan-500/10 border-cyan-500/25',
  },
};

function resolveCourseKind(course: { kind?: string; title?: string }): CourseKind {
  if (course.kind === 'collection' || course.kind === 'survey' || course.kind === 'offline' || course.kind === 'exam' || course.kind === 'slides' || course.kind === 'material' || course.kind === 'video') {
    return course.kind;
  }
  const title = (course.title || '').trim();
  if (/考试|测验/.test(title) && !/(软件测试|压力测试|接口测试|性能测试|自动化测试|测试用例|单元测试)/.test(title)) return 'exam';
  if (/(^|\s)(ppt课件|课件|幻灯片)(\s|$)/i.test(title) || /[-_]课件$/i.test(title)) return 'slides';
  if (/文档|阅读材料|参考资料|手册/i.test(title)) return 'material';
  return 'video';
}

function cx(...values: Array<string | false | null | undefined>): string {
  return values.filter(Boolean).join(' ');
}

function formatDuration(seconds: number): string {
  if (seconds <= 0) return '时长未知';
  const minutes = Math.ceil(seconds / 60);
  if (minutes < 60) return String(minutes) + ' 分钟';
  return String(Math.floor(minutes / 60)) + ' 小时 ' + String(minutes % 60) + ' 分';
}

function formatSyncTime(timestamp: number): string {
  return timestamp ? new Date(timestamp * 1000).toLocaleString() : '尚未同步';
}

function currentHost(url: string | null): string {
  if (!url) return '';
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

export function VideoTasks() {
  const [dashboard, setDashboard] = useState<VideoTaskDashboard>(EMPTY_DASHBOARD);
  const [loading, setLoading] = useState(true);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [expandedTopics, setExpandedTopics] = useState<Set<string>>(new Set());
  const [expandedCollections, setExpandedCollections] = useState<Set<string>>(new Set());
  const [noSubCoursesIds, setNoSubCoursesIds] = useState<Set<string>>(new Set());
  const [deleteConfirmTopic, setDeleteConfirmTopic] = useState<TopicItem | null>(null);
  const [message, setMessage] = useState<{ text: string; error: boolean } | null>(null);
  const tickRunning = useRef(false);
  const tickStartedAt = useRef(0);
  const initialLoadedRef = useRef(false);

  const showMessage = useCallback((text: string, error = false) => {
    setMessage({ text, error });
    window.setTimeout(() => setMessage(null), 4500);
  }, []);

  const refreshDashboard = useCallback(async () => {
    try {
      const next = await invoke<VideoTaskDashboard>('get_video_task_dashboard');
      setDashboard(next);
      if (!initialLoadedRef.current) {
        initialLoadedRef.current = true;
        if (next.topics.length > 0) {
          setExpandedTopics(new Set([next.topics[0].id]));
        }
      }
    } catch (error) {
      showMessage(String(error), true);
    } finally {
      setLoading(false);
    }
  }, [showMessage]);

  const tickAndRefresh = useCallback(async () => {
    const nowTs = Date.now();
    // 看门狗保护：若上一次调度超过 10 秒未释放锁（可能因 IPC 挂起），强制解锁恢复轮询
    if (tickRunning.current) {
      if (nowTs - tickStartedAt.current > 10000) {
        tickRunning.current = false;
      } else {
        return;
      }
    }
    tickRunning.current = true;
    tickStartedAt.current = nowTs;
    try {
      await invoke('tick_video_queue');
      await refreshDashboard();
    } catch (error) {
      showMessage(String(error), true);
    } finally {
      tickRunning.current = false;
    }
  }, [refreshDashboard, showMessage]);

  useEffect(() => {
    refreshDashboard();
    const timer = window.setInterval(tickAndRefresh, 2500);
    window.addEventListener('focus', refreshDashboard);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener('focus', refreshDashboard);
    };
  }, [refreshDashboard, tickAndRefresh]);

  const overallProgress = useMemo(() => (
    dashboard.stats.total > 0
      ? Math.round((dashboard.stats.completed / dashboard.stats.total) * 100)
      : 0
  ), [dashboard.stats.completed, dashboard.stats.total]);

  const runAction = async (key: string, action: () => Promise<void>, success?: string) => {
    setBusyKey(key);
    try {
      await action();
      if (success) showMessage(success);
      await refreshDashboard();
    } catch (error) {
      showMessage(String(error), true);
    } finally {
      setBusyKey(null);
    }
  };

  const openSite = (provider: Provider) => runAction(
    'open-' + provider,
    () => invoke('open_video_learning_site', { provider }),
  );

  const importTopic = (provider: Provider) => runAction(
    'import-' + provider,
    async () => {
      const result = await invoke<ImportSummary>('import_current_video_topic', { provider });
      showMessage(
        '已导入“' + result.topicTitle + '”：' + String(result.imported) +
        ' 项，已完成 ' + String(result.completed) + ' 项，需本人处理 ' + String(result.manual) + ' 项。',
      );
    },
  );

  const openTopic = (topic: TopicItem) => runAction(
    'open-topic-' + topic.id,
    () => invoke('open_video_topic', { topicId: topic.id }),
  );

  const syncTopic = (topic: TopicItem) => runAction(
    'sync-' + topic.id,
    async () => {
      const result = await invoke<ImportSummary>('sync_video_topic', { topicId: topic.id });
      showMessage('已同步“' + result.topicTitle + '”的最新平台状态。');
    },
  );

  const updateSettings = (patch: Partial<VideoTaskSettings>) => {
    const next = { ...dashboard.settings, ...patch };
    setDashboard((current) => ({ ...current, settings: next }));
    void runAction('settings', () => invoke('update_video_task_settings', { settings: next }));
  };

  const toggleTopic = (topicId: string) => {
    setExpandedTopics((current) => {
      const next = new Set(current);
      if (next.has(topicId)) next.delete(topicId);
      else next.add(topicId);
      return next;
    });
  };

  const toggleCollection = (courseId: string) => {
    setExpandedCollections((current) => {
      const next = new Set(current);
      if (next.has(courseId)) next.delete(courseId);
      else next.add(courseId);
      return next;
    });
  };

  const expandCourse = (course: CourseItem) => runAction(
    'expand-course-' + course.id,
    async () => {
      const result = await invoke<ExpandCourseResult>('expand_video_course', { courseId: course.id });
      if (result.expanded) {
        setNoSubCoursesIds((prev) => {
          const next = new Set(prev);
          next.delete(course.id);
          return next;
        });
        setExpandedCollections((prev) => new Set(prev).add(course.id));
        showMessage(`已展开《${course.title}》下的 ${result.childCount} 个子课程。`);
      } else {
        setNoSubCoursesIds((prev) => new Set(prev).add(course.id));
        showMessage(`《${course.title}》下未发现多个子课程，保持单行显示。`);
      }
    },
  );

  const activeTasks = useMemo(() => {
    const list: Array<{ topicId: string; topicTitle: string; course: CourseItem }> = [];
    for (const topic of dashboard.topics) {
      for (const course of topic.courses) {
        if (course.kind === 'collection' && course.children && course.children.length > 0) {
          for (const child of course.children) {
            if (child.status === 'opening' || child.status === 'playing' || child.status === 'verifying') {
              list.push({ topicId: topic.id, topicTitle: topic.title, course: child });
            }
          }
        } else if (course.status === 'opening' || course.status === 'playing' || course.status === 'verifying') {
          list.push({ topicId: topic.id, topicTitle: topic.title, course });
        }
      }
    }
    return list;
  }, [dashboard.topics]);

  if (loading) {
    return (
      <div className="h-full flex items-center justify-center th-text-muted">
        <Loader2 className="w-5 h-5 animate-spin mr-2" />
        正在加载学习任务…
      </div>
    );
  }

  return (
    <div className="max-w-7xl mx-auto w-full pb-10">
      <header className="mb-6 flex flex-col xl:flex-row xl:items-end xl:justify-between gap-5">
        <div className="flex items-center gap-3">
          <div className="w-11 h-11 rounded-xl bg-indigo-500/15 border border-indigo-500/25 flex items-center justify-center">
            <GraduationCap className="w-6 h-6 text-indigo-400" />
          </div>
          <div>
            <h1 className="text-3xl font-bold tracking-tight th-text">学习任务管理台</h1>
            <p className="text-sm th-text-3 mt-1">导入专题、顺序播放课程视频，并以平台状态作为最终完成依据。</p>
          </div>
        </div>
        <div className="flex flex-wrap gap-2">
          <div className={cx(
            'px-3 py-2 rounded-lg border text-xs font-semibold flex items-center gap-2',
            dashboard.settings.running
              ? 'bg-emerald-500/10 border-emerald-500/30 text-emerald-400'
              : 'th-bg-card th-border th-text-muted',
          )}>
            <span className={cx(
              'w-2 h-2 rounded-full',
              dashboard.settings.running ? 'bg-emerald-400 animate-pulse' : 'bg-slate-500',
            )} />
            {dashboard.settings.running ? '队列运行中' : '队列已暂停'}
          </div>
        </div>
      </header>

      {message && (
        <div className={cx(
          'mb-5 px-4 py-3 rounded-xl border text-sm',
          message.error
            ? 'bg-rose-500/10 border-rose-500/30 text-rose-300'
            : 'bg-emerald-500/10 border-emerald-500/30 text-emerald-300',
        )}>
          {message.text}
        </div>
      )}

      <section className="grid grid-cols-1 xl:grid-cols-2 gap-4 mb-5">
        {dashboard.sources.map((source) => (
          <div key={source.provider} className="th-bg-card border th-border rounded-xl p-5 shadow-xl">
            <div className="flex items-start justify-between gap-4">
              <div className="flex items-start gap-3 min-w-0">
                <div className={cx(
                  'w-10 h-10 rounded-lg flex items-center justify-center border',
                  source.windowOpen
                    ? 'bg-emerald-500/10 border-emerald-500/25 text-emerald-400'
                    : 'th-bg-surface th-border-subtle th-text-muted',
                )}>
                  <BookOpen className="w-5 h-5" />
                </div>
                <div className="min-w-0">
                  <h2 className="font-semibold th-text-2">{source.name}</h2>
                  <div className="text-xs th-text-muted mt-1 truncate">
                    {source.windowOpen ? '学习窗口已打开 · ' + currentHost(source.currentUrl) : '尚未打开学习窗口'}
                  </div>
                  <div className="text-[11px] th-text-faint mt-1 truncate select-text">{source.homeUrl}</div>
                </div>
              </div>
              <span className={cx(
                'text-[11px] px-2 py-1 rounded-md border',
                source.blockedReason
                  ? 'text-rose-400 border-rose-500/25 bg-rose-500/10'
                  : source.currentUrl?.toLowerCase().includes('/login') || source.currentUrl?.toLowerCase().includes('/sso')
                  ? 'text-amber-400 border-amber-500/25 bg-amber-500/10'
                  : dashboard.settings.running && source.windowOpen
                  ? 'text-indigo-400 border-indigo-500/25 bg-indigo-500/10'
                  : source.windowOpen
                  ? 'text-emerald-400 border-emerald-500/25 bg-emerald-500/10'
                  : 'th-text-muted th-border',
              )}>
                {source.blockedReason
                  ? '队列待恢复'
                  : source.currentUrl?.toLowerCase().includes('/login') || source.currentUrl?.toLowerCase().includes('/sso')
                  ? '需扫码/登录'
                  : dashboard.settings.running && source.windowOpen
                  ? '静默运行中'
                  : source.windowOpen
                  ? '会话已连接'
                  : '未连接'}
              </span>
            </div>
            {source.blockedReason && (
              <div className="mt-3 px-3 py-2 rounded-lg bg-rose-500/10 border border-rose-500/30 flex items-center justify-between gap-3 text-xs text-rose-800 dark:text-rose-300">
                <span className="flex items-center gap-1.5 min-w-0">
                  <AlertTriangle className="w-4 h-4 text-rose-600 dark:text-rose-400 shrink-0" />
                  <span>
                    {source.blockedReason.includes('登录')
                      ? '队列曾因登录问题暂停。请打开学习窗口确认；若已显示个人首页，无需重新登录，点击“确认后继续”。'
                      : source.blockedReason}
                  </span>
                </span>
                <button
                  onClick={() => void runAction(
                    'resume-' + source.provider,
                    async () => {
                      await invoke('resume_video_platform', { provider: source.provider });
                      await invoke('tick_video_queue');
                    },
                    '已恢复该平台队列播放。',
                  )}
                  className="px-2.5 py-1 rounded bg-rose-500/20 hover:bg-rose-500/30 text-rose-800 dark:text-rose-200 border border-rose-500/40 text-[11px] font-semibold shrink-0"
                >
                  确认后继续
                </button>
              </div>
            )}
            {(() => {
              const providerTopics = dashboard.topics.filter((t) => t.provider === source.provider);
              const hasTopics = providerTopics.length > 0;
              const hasIncomplete = providerTopics.some((t) => t.progress < 100);
              const isLogin = source.currentUrl?.toLowerCase().includes('/login') || source.currentUrl?.toLowerCase().includes('/sso');

              return (
                <div className="mt-4 flex flex-wrap gap-2">
                  <button
                    onClick={() => void openSite(source.provider)}
                    disabled={busyKey === 'open-' + source.provider}
                    title={
                      isLogin
                        ? '打开窗口完成扫码/账号登录'
                        : hasIncomplete
                        ? '直达当前学习的专题大纲页；若需选其他专题可在窗口中直接切换'
                        : hasTopics
                        ? '直达最近专题大纲页；若需选其他专题可在窗口中直接切换'
                        : '打开平台首页选择要学习的专题'
                    }
                    className={cx(
                      'px-3 py-2 disabled:opacity-50 text-white rounded-lg text-xs font-semibold flex items-center gap-2',
                      isLogin
                        ? 'bg-amber-600 hover:bg-amber-500'
                        : 'bg-indigo-600 hover:bg-indigo-500'
                    )}
                  >
                    {busyKey === 'open-' + source.provider
                      ? <Loader2 className="w-3.5 h-3.5 animate-spin" />
                      : <ExternalLink className="w-3.5 h-3.5" />}
                    {isLogin
                      ? '打开完成登录'
                      : hasIncomplete
                      ? '直达当前专题'
                      : hasTopics
                      ? '打开最近专题'
                      : '打开/选择专题'}
                  </button>
                  <button
                    onClick={() => void importTopic(source.provider)}
                    disabled={!source.windowOpen || busyKey === 'import-' + source.provider}
                    className="px-3 py-2 th-bg-input-alt border th-border-subtle th-text-2 rounded-lg text-xs font-semibold flex items-center gap-2 disabled:opacity-40 th-hover-surface"
                  >
                    {busyKey === 'import-' + source.provider
                      ? <Loader2 className="w-3.5 h-3.5 animate-spin" />
                      : <RefreshCw className="w-3.5 h-3.5" />}
                    导入当前专题
                  </button>
                </div>
              );
            })()}
          </div>
        ))}
      </section>

      <section className="grid grid-cols-2 md:grid-cols-4 xl:grid-cols-7 gap-3 mb-5">
        {[
          { label: '整体进度', value: String(overallProgress) + '%', color: 'text-indigo-400' },
          { label: '课程总数', value: dashboard.stats.total, color: 'th-text' },
          { label: '已完成', value: dashboard.stats.completed, color: 'text-emerald-400' },
          { label: '待播放', value: dashboard.stats.pending, color: 'text-sky-400' },
          { label: '已暂停', value: dashboard.stats.paused, color: 'text-amber-400' },
          { label: '已跳过', value: dashboard.stats.skipped, color: 'text-slate-400' },
          { label: '异常处理', value: dashboard.stats.attention + dashboard.stats.manual, color: 'text-rose-400' },
        ].map((item) => (
          <div key={item.label} className="th-bg-card border th-border rounded-xl px-4 py-3">
            <div className="text-[11px] th-text-muted">{item.label}</div>
            <div className={cx('text-2xl font-bold tabular-nums mt-1', item.color)}>{item.value}</div>
          </div>
        ))}
      </section>

      <section className="th-bg-card border th-border rounded-xl p-5 mb-5 shadow-xl">
        <div className="flex flex-col xl:flex-row xl:items-center xl:justify-between gap-5">
          <div>
            <div className="flex items-center gap-2 mb-2">
              <Gauge className="w-4 h-4 text-indigo-400" />
              <h2 className="text-sm font-semibold th-text-2">队列运行策略</h2>
            </div>
            <p className="text-xs th-text-muted">按专题列表顺序播放，播完当前专题再进入下一个；跨站并行时，每个平台各播一门。</p>
          </div>
          <div className="flex flex-wrap items-center gap-4">
            <div className="flex items-center gap-1 p-1 rounded-lg th-bg-input border th-border-subtle">
              {[1, 1.5, 2].map((speed) => (
                <button
                  key={speed}
                  onClick={() => updateSettings({ speed })}
                  className={cx(
                    'px-3 py-1.5 rounded-md text-xs font-semibold transition-colors',
                    dashboard.settings.speed === speed ? 'bg-indigo-600 text-white' : 'th-text-3 th-hover-surface',
                  )}
                >
                  {speed}×
                </button>
              ))}
            </div>
            <button
              onClick={() => updateSettings({ muted: !dashboard.settings.muted })}
              className={cx(
                'px-3 py-2 rounded-lg border text-xs font-semibold flex items-center gap-2',
                dashboard.settings.muted
                  ? 'bg-rose-500/10 border-rose-500/25 text-rose-400'
                  : 'th-bg-input-alt th-border-subtle th-text-2',
              )}
            >
              {dashboard.settings.muted ? <VolumeX className="w-3.5 h-3.5" /> : <Volume2 className="w-3.5 h-3.5" />}
              {dashboard.settings.muted ? '静音' : '声音开启'}
            </button>
            <label className="flex items-center gap-2 text-xs th-text-3 cursor-pointer">
              <input
                type="checkbox"
                checked={dashboard.settings.crossSiteParallel}
                onChange={(event) => updateSettings({ crossSiteParallel: event.target.checked })}
                className="accent-indigo-500"
              />
              跨站并行（最多 2 路）
            </label>
            <label
              className="flex items-center gap-2 text-xs th-text-3 cursor-pointer"
              title="开启时 PPT/文档课件也在纯后台静默学习，不自动弹出窗口；关闭则队列自动跳过 PPT/文档，仅播放视频"
            >
              <input
                type="checkbox"
                checked={dashboard.settings.autoPlaySlides}
                onChange={(event) => updateSettings({ autoPlaySlides: event.target.checked })}
                className="accent-indigo-500"
              />
              自动播放 PPT/文档
            </label>
            {dashboard.settings.running && (dashboard.stats.running > 0 || dashboard.stats.pending > 0 || dashboard.stats.paused > 0) ? (
              <button
                onClick={() => void runAction('pause', () => invoke('pause_video_queue'), '队列已暂停。')}
                className="px-4 py-2.5 rounded-lg border border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300 text-sm font-semibold flex items-center gap-2"
              >
                <Pause className="w-4 h-4" />
                暂停队列
              </button>
            ) : (
              <button
                onClick={() => void runAction('start', async () => {
                  await invoke('start_video_queue');
                  await invoke('tick_video_queue');
                }, '队列已开始运行。')}
                disabled={(dashboard.nextCourses.length === 0 && dashboard.stats.pending === 0 && dashboard.stats.paused === 0) || busyKey !== null}
                className="px-4 py-2.5 rounded-lg bg-emerald-600 hover:bg-emerald-500 disabled:opacity-40 text-white text-sm font-semibold flex items-center gap-2"
                title={dashboard.nextCourses.length === 0 && dashboard.stats.pending === 0 && dashboard.stats.paused === 0
                  ? '暂无可播放课程；需要登录、跳过或异常的课程请先处理'
                  : '按专题顺序播放，优先续播暂停的课程'}
              >
                {busyKey === 'start'
                  ? <Loader2 className="w-4 h-4 animate-spin" />
                  : <Play className="w-4 h-4 fill-current" />}
                {busyKey === 'start' ? '正在启动…' : '开始队列'}
              </button>
            )}
          </div>
        </div>
        {activeTasks.length > 0 && (
          <div className="mt-4 pt-4 border-t th-border flex flex-wrap items-center gap-3">
            <span className="text-xs font-semibold th-text-muted flex items-center gap-2 shrink-0">
              <span className="relative flex h-2 w-2">
                <span className="animate-ping absolute inline-flex h-full w-full rounded-full bg-emerald-400 opacity-75" />
                <span className="relative inline-flex rounded-full h-2 w-2 bg-emerald-500" />
              </span>
              当前正在播放：
            </span>
            {activeTasks.map(({ topicId, topicTitle, course }) => (
              <button
                key={course.id}
                onClick={() => {
                  setExpandedTopics((prev) => new Set(prev).add(topicId));
                  document.getElementById('topic-' + topicId)?.scrollIntoView({ behavior: 'smooth', block: 'center' });
                }}
                className="px-3 py-1.5 rounded-lg bg-indigo-500/10 border border-indigo-500/30 text-xs flex items-center gap-2 hover:bg-indigo-500/20 hover:border-indigo-500/50 transition-colors text-left"
                title="点击展开并定位到该专题"
              >
                <span className="text-indigo-400 font-semibold">【{topicTitle}】</span>
                <span className="th-text-2 font-medium truncate max-w-xs">{course.title}</span>
                <span className="text-emerald-400 font-bold tabular-nums">{Math.round(course.progress)}%</span>
              </button>
            ))}
          </div>
        )}
        {dashboard.nextCourses && dashboard.nextCourses.length > 0 && (
          <div className="mt-3 pt-3 border-t th-border flex flex-wrap items-center gap-3">
            <span className="text-xs font-semibold th-text-muted flex items-center gap-2 shrink-0">
              <Clock3 className="w-3.5 h-3.5 text-sky-400" />
              下一节：
            </span>
            {dashboard.nextCourses.map((next) => (
              <button
                key={next.courseId}
                onClick={() => {
                  setExpandedTopics((prev) => new Set(prev).add(next.topicId));
                  document.getElementById('topic-' + next.topicId)?.scrollIntoView({ behavior: 'smooth', block: 'center' });
                }}
                className="px-3 py-1 rounded-lg bg-sky-500/10 border border-sky-500/25 text-xs flex items-center gap-2 hover:bg-sky-500/20 transition-colors text-left"
                title="点击定位到该课程"
              >
                <span className="text-sky-400 font-semibold">【{next.topicTitle}】</span>
                <span className="th-text-2 font-medium truncate max-w-xs">{next.title}</span>
                {next.paused ? (
                  <span className="text-[10px] px-1.5 py-0.5 rounded border text-amber-400 bg-amber-500/10 border-amber-500/25 font-semibold">优先续播</span>
                ) : (
                  <span className="text-[10px] px-1.5 py-0.5 rounded border text-sky-400 bg-sky-500/10 border-sky-500/25">排队中</span>
                )}
              </button>
            ))}
          </div>
        )}
      </section>

      <section className="mb-5 rounded-xl border border-orange-500/25 bg-orange-500/10 px-5 py-4">
        <div className="flex items-start gap-3">
          <ShieldCheck className="w-5 h-5 text-orange-600 dark:text-orange-400 shrink-0 mt-0.5" />
          <div className="text-xs text-orange-950/85 dark:text-orange-200/80 leading-relaxed">
            <h3 className="text-sm font-semibold text-orange-900 dark:text-orange-300 mb-1.5">学习与处理说明</h3>
            <div className="space-y-1">
              <div className="flex items-start gap-1.5">
                <span className="inline-block w-1.5 h-1.5 rounded-full bg-orange-600 dark:bg-orange-400/80 mt-1.5 shrink-0" />
                <span><strong className="text-orange-950 dark:text-orange-200 font-semibold">需本人处理</strong>：考试、测验、问卷与线下课（需本人完成）。</span>
              </div>
              <div className="flex items-start gap-1.5">
                <span className="inline-block w-1.5 h-1.5 rounded-full bg-orange-600 dark:bg-orange-400/80 mt-1.5 shrink-0" />
                <span><strong className="text-orange-950 dark:text-orange-200 font-semibold">自动学习支持</strong>：视频与 PPT/PDF 课件（页面停留满足平台时长即可累计学时）。</span>
              </div>
            </div>
            <p className="mt-2 text-orange-900/70 dark:text-orange-200/60">
              答题完成后，点击“同步专题”即可更新平台完成状态。
            </p>
          </div>
        </div>
      </section>

      <section className="th-bg-card border th-border rounded-xl overflow-hidden shadow-xl">
        <div className="px-5 py-4 border-b th-border flex items-center justify-between th-bg-surface-h">
          <div className="flex items-center gap-2">
            <BookOpen className="w-4 h-4 text-indigo-400" />
            <h2 className="text-sm font-semibold th-text-2">已导入专题</h2>
          </div>
          <span className="text-xs th-text-muted">{dashboard.topics.length} 个专题</span>
        </div>

        {dashboard.topics.length === 0 ? (
          <div className="py-16 text-center px-6">
            <BookOpen className="w-10 h-10 th-text-ghost mx-auto mb-3" />
            <p className="text-sm th-text-3">还没有导入专题</p>
            <p className="text-xs th-text-muted mt-2">先登录平台，进入专题课程列表页，然后点击“导入当前专题”。</p>
          </div>
        ) : (
          <div className="divide-y th-divide">
            {dashboard.topics.map((topic) => {
              const expanded = expandedTopics.has(topic.id);
              const providerName = topic.provider === 'ulearn' ? '银联乐学' : 'YS学堂';
              const denominator = topic.totalCount || topic.courses.length;
              const numerator = topic.completedCount || topic.courses.filter((course) => course.status === 'completed').length;
              const activeCourse = (() => {
                for (const c of topic.courses) {
                  if (c.kind === 'collection' && c.children) {
                    const activeChild = c.children.find((ch) => ch.status === 'opening' || ch.status === 'playing' || ch.status === 'verifying');
                    if (activeChild) return activeChild;
                  } else if (c.status === 'opening' || c.status === 'playing' || c.status === 'verifying') {
                    return c;
                  }
                }
                return undefined;
              })();
              return (
                <div
                  key={topic.id}
                  id={'topic-' + topic.id}
                  className={cx(
                    'transition-colors duration-200',
                    activeCourse && 'bg-indigo-500/[0.04]'
                  )}
                >
                  <div className="px-5 py-4 flex items-center gap-4 th-hover-surface">
                    <button
                      onClick={() => toggleTopic(topic.id)}
                      className="p-1 rounded-md th-text-muted hover:text-indigo-400 th-hover-surface shrink-0"
                      aria-label={expanded ? '收起专题' : '展开专题'}
                    >
                      <ChevronRight className={cx('w-4 h-4 transition-transform duration-200', expanded && 'rotate-90 text-indigo-400')} />
                    </button>
                    <div
                      onClick={() => toggleTopic(topic.id)}
                      className="min-w-0 flex-1 cursor-pointer"
                    >
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="text-[11px] px-2 py-0.5 rounded bg-indigo-500/10 text-indigo-400 border border-indigo-500/20">
                          {providerName}
                        </span>
                        <h3 className="text-sm font-semibold th-text-2 truncate">{topic.title}</h3>
                        {activeCourse && (
                          <span className="text-[11px] px-2.5 py-0.5 rounded-full bg-emerald-500/10 text-emerald-400 border border-emerald-500/30 font-medium flex items-center gap-1.5 animate-pulse">
                            <Loader2 className="w-3 h-3 animate-spin" />
                            正在播放: {activeCourse.title} ({Math.round(activeCourse.progress)}%)
                          </span>
                        )}
                      </div>
                      <div className="mt-2 flex items-center gap-3">
                        <div className="h-1.5 rounded-full th-bg-surface flex-1 max-w-sm overflow-hidden">
                          <div className="h-full bg-emerald-500 rounded-full" style={{ width: String(Math.min(100, topic.progress)) + '%' }} />
                        </div>
                        <span className="text-xs th-text-muted tabular-nums">
                          {numerator}/{denominator} · {Math.round(topic.progress)}%
                        </span>
                        <span className="text-[11px] th-text-faint hidden lg:inline">同步于 {formatSyncTime(topic.lastSyncedAt)}</span>
                      </div>
                    </div>
                    <div className="flex items-center gap-1 shrink-0">
                      <button
                        onClick={() => void openTopic(topic)}
                        disabled={busyKey === 'open-topic-' + topic.id}
                        className="p-2 rounded-lg th-text-muted hover:text-indigo-400 th-hover-surface"
                        title="打开专题页面"
                      >
                        {busyKey === 'open-topic-' + topic.id ? (
                          <Loader2 className="w-4 h-4 animate-spin" />
                        ) : (
                          <ExternalLink className="w-4 h-4" />
                        )}
                      </button>
                      <button
                        onClick={() => void runAction(
                          'reset-' + topic.id,
                          () => invoke('reset_video_topic', { topicId: topic.id }),
                          '专题所有课程已重置为待播放状态。',
                        )}
                        disabled={busyKey === 'reset-' + topic.id}
                        className="p-2 rounded-lg th-text-muted hover:text-amber-400 th-hover-surface"
                        title="重置本专题（重新设为待播放）"
                      >
                        <Undo2 className={cx('w-4 h-4', busyKey === 'reset-' + topic.id && 'animate-spin')} />
                      </button>
                      <button
                        onClick={() => void syncTopic(topic)}
                        className="p-2 rounded-lg th-text-muted hover:text-indigo-400 th-hover-surface"
                        title="同步专题"
                      >
                        <RefreshCw className={cx('w-4 h-4', busyKey === 'sync-' + topic.id && 'animate-spin')} />
                      </button>
                      <button
                        onClick={() => setDeleteConfirmTopic(topic)}
                        className="p-2 rounded-lg th-text-muted hover:text-rose-400 hover:bg-rose-500/10"
                        title="从管理台移除"
                      >
                        <Trash2 className="w-4 h-4" />
                      </button>
                    </div>
                  </div>

                  {expanded && (
                    <div className="border-t th-border bg-black/5">
                      {topic.courses.map((course) => {
                        const renderCourseRow = (item: CourseItem, isChild: boolean) => {
                          const kindKey = resolveCourseKind(item);
                          const isCollection = kindKey === 'collection';
                          const isFolderLike = isCollection || Boolean(item.isFolder);
                          const children = item.children || [];
                          const isColExpanded = isCollection && (expandedCollections.has(item.id) || children.some((c) => c.status === 'opening' || c.status === 'playing' || c.status === 'verifying'));
                          const completedChildCount = children.filter((c) => c.status === 'completed').length;
                          const kind = KIND_META[kindKey] || KIND_META.video;
                          const visualKind = isFolderLike ? KIND_META.collection : kind;
                          const status = STATUS_META[item.status] || STATUS_META.pending;
                          const KindIcon = isFolderLike ? (isColExpanded ? FolderOpen : Folder) : kind.icon;
                          const isLoginError = (item.status === 'attention' || item.status === 'paused') && Boolean(item.lastError?.includes('登录'));
                          const isSkipped = item.status === 'attention' && Boolean(item.lastError?.includes('跳过'));
                          const statusLabel = isLoginError
                            ? '需要登录'
                            : isSkipped
                            ? '已自动跳过'
                            : (item.status === 'playing' ? '正在播放 ' + Math.round(item.progress) + '%' : status.label);
                          const statusClasses = isLoginError
                            ? 'text-amber-400 bg-amber-500/10 border-amber-500/30'
                            : isSkipped
                            ? 'text-amber-400 bg-amber-500/10 border-amber-500/30'
                            : status.classes;
                          const canProbeSubCourses = !isChild && topic.provider === 'merchant' && !isCollection && Boolean(item.isFolder) && !noSubCoursesIds.has(item.id);
                          const showLeadingToggle = isCollection || canProbeSubCourses;
                          const isExpandingThis = busyKey === 'expand-course-' + item.id;
                          const handleLeadingToggle = () => {
                            if (isCollection) {
                              toggleCollection(item.id);
                            } else if (canProbeSubCourses && busyKey === null) {
                              void expandCourse(item);
                            }
                          };
                          return (
                            <div key={item.id}>
                              <div className={cx(
                                'py-3.5 border-b last:border-b-0 th-border flex items-center gap-4',
                                isChild ? 'px-6 ml-14 bg-black/[0.06]' : 'px-6 ml-7',
                                isFolderLike && 'cursor-pointer th-hover-surface',
                              )}
                              onClick={isFolderLike ? () => handleLeadingToggle() : undefined}
                              >
                                {!isChild && (
                                  showLeadingToggle ? (
                                    <button
                                      onClick={(e) => { e.stopPropagation(); handleLeadingToggle(); }}
                                      disabled={!isCollection && busyKey !== null}
                                      className="p-1 -ml-2 rounded-md th-text-muted hover:text-cyan-400 th-hover-surface shrink-0 disabled:opacity-40"
                                      title={isCollection ? (isColExpanded ? '收起子课程' : '展开子课程') : '点击探查并展开该课程下的子课程'}
                                      aria-label={isCollection ? (isColExpanded ? '收起子课程' : '展开子课程') : '展开子课程'}
                                    >
                                      {isExpandingThis ? (
                                        <Loader2 className="w-4 h-4 animate-spin text-cyan-400" />
                                      ) : (
                                        <ChevronRight className={cx('w-4 h-4 transition-transform duration-200', isColExpanded && 'rotate-90 text-cyan-400')} />
                                      )}
                                    </button>
                                  ) : (
                                    <span className="w-6 -ml-2 shrink-0" aria-hidden="true" />
                                  )
                                )}
                                <div className={cx('w-9 h-9 rounded-lg flex items-center justify-center shrink-0 border', visualKind.classes)} title={visualKind.label}>
                                  <KindIcon className="w-4 h-4" />
                                </div>
                                <div className="min-w-0 flex-1">
                                  <div className="flex flex-wrap items-center gap-2">
                                    <span className="text-sm font-medium th-text-2 truncate">{item.title}</span>
                                    <span className={cx('text-[10px] px-1.5 py-0.5 rounded border flex items-center gap-1', statusClasses)}>
                                      {(item.status === 'opening' || item.status === 'playing') && <Loader2 className="w-2.5 h-2.5 animate-spin" />}
                                      {statusLabel}
                                    </span>
                                    <span className={cx('text-[10px] px-1.5 py-0.5 rounded border font-medium', visualKind.badgeClasses)}>
                                      {isCollection ? `课程目录 · ${completedChildCount}/${children.length}` : visualKind.label}
                                    </span>
                                  </div>
                                  <div className="flex flex-wrap items-center gap-3 mt-1.5 text-[11px] th-text-muted">
                                    {item.sectionTitle && !isChild && <span>{item.sectionTitle}</span>}
                                    <span className="flex items-center gap-1">
                                      <Clock3 className="w-3 h-3" />
                                      {formatDuration(item.durationSeconds)}
                                    </span>
                                    {(item.status === 'playing' || isCollection) ? (
                                      <div className="flex items-center gap-2">
                                        <div className="w-20 h-1.5 rounded-full th-bg-surface overflow-hidden">
                                          <div
                                            className={cx('h-full rounded-full transition-all duration-300', isCollection ? 'bg-cyan-500' : 'bg-indigo-500')}
                                            style={{ width: String(Math.max(item.progress > 0 ? 4 : 0, Math.min(100, item.progress))) + '%' }}
                                          />
                                        </div>
                                        <span className={cx('font-medium tabular-nums', isCollection ? 'text-cyan-400' : 'text-indigo-400')}>
                                          {Math.round(item.progress)}%
                                        </span>
                                      </div>
                                    ) : (
                                      <span>平台进度 {Math.round(item.progress)}%</span>
                                    )}
                                    {(item.status === 'attention' || item.status === 'skipped' || item.status === 'paused') && item.lastError && (
                                      <span className={cx('flex items-center gap-1', (isLoginError || isSkipped) ? 'text-amber-400 font-medium' : 'text-rose-400')}>
                                        <AlertTriangle className="w-3 h-3" />{item.lastError}
                                      </span>
                                    )}
                                  </div>
                                </div>
                                <div className="flex items-center gap-2 shrink-0" onClick={(e) => e.stopPropagation()}>
                                  {/* 已展开的课程目录支持轻量刷新子课进度 */}
                                  {!isChild && topic.provider === 'merchant' && isCollection && (
                                    <button
                                      onClick={() => void expandCourse(item)}
                                      disabled={busyKey !== null}
                                      className="p-1.5 rounded-md th-text-muted hover:text-cyan-400 th-hover-surface disabled:opacity-50"
                                      title="重新拉取并刷新子课程进度"
                                    >
                                      {busyKey === 'expand-course-' + item.id
                                        ? <Loader2 className="w-3.5 h-3.5 animate-spin text-cyan-400" />
                                        : <RefreshCw className="w-3.5 h-3.5" />}
                                    </button>
                                  )}
                                  {/* 视频课程仅在当前播放中展示打开按钮，避免同时打开多个视频引发平台冲突报错；非视频类资源（目录/考试/课件/问卷等）或需登录时展示相应打开按钮 */}
                                  {(isLoginError || (kindKey === 'video' ? (item.status === 'opening' || item.status === 'playing') : true)) && (
                                    <button
                                      onClick={() => void runAction(
                                        'open-course-' + item.id,
                                        () => isLoginError
                                          ? invoke('open_video_learning_site', { provider: topic.provider })
                                          : invoke('open_video_course', { courseId: item.id }),
                                      )}
                                      className={cx(
                                        'px-3 py-1.5 rounded-md border text-xs font-semibold flex items-center gap-1.5 th-hover-surface',
                                        isLoginError
                                          ? 'border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300 hover:bg-amber-500/20'
                                          : 'th-border-subtle th-bg-input-alt th-text-2'
                                      )}
                                      title={isLoginError ? '打开窗口完成扫码/账号登录' : '打开网页窗口查看内容'}
                                    >
                                      <ExternalLink className="w-3.5 h-3.5" />
                                      {isLoginError ? '打开登录' : isCollection ? '打开目录' : kindKey === 'survey' ? '打开问卷' : kindKey === 'offline' ? '查看线下课' : kindKey === 'exam' ? '打开考试' : kindKey === 'slides' ? '打开课件' : kindKey === 'material' ? '打开资料' : '打开内容'}
                                    </button>
                                  )}
                                  {!isCollection && (item.status === 'opening' || item.status === 'playing') && (
                                    <>
                                      <button
                                        onClick={() => void runAction(
                                          'pause-course-' + item.id,
                                          () => invoke('pause_video_course', { courseId: item.id }),
                                          '队列已暂停，再次开始时优先续播暂停的课程。',
                                        )}
                                        disabled={busyKey === 'pause-course-' + item.id}
                                        className="px-3 py-1.5 rounded-md border border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300 text-xs font-semibold flex items-center gap-1.5 hover:bg-amber-500/20 disabled:opacity-50"
                                        title="暂停队列并保留当前进度"
                                      >
                                        {busyKey === 'pause-course-' + item.id
                                          ? <Loader2 className="w-3.5 h-3.5 animate-spin" />
                                          : <Pause className="w-3.5 h-3.5" />}
                                        暂停
                                      </button>
                                      <button
                                        onClick={() => void runAction(
                                          'skip-course-' + item.id,
                                          async () => {
                                            await invoke('skip_video_course', { courseId: item.id });
                                            await invoke('tick_video_queue');
                                          },
                                          '已跳过当前课程；如需重新学习，请点击重试。',
                                        )}
                                        disabled={busyKey === 'skip-course-' + item.id}
                                        className="px-3 py-1.5 rounded-md border border-slate-500/30 bg-slate-500/10 text-slate-700 dark:text-slate-300 text-xs font-semibold flex items-center gap-1.5 hover:bg-slate-500/20 disabled:opacity-50"
                                        title="跳过当前视频，开始播放下一个"
                                      >
                                        {busyKey === 'skip-course-' + item.id
                                          ? <Loader2 className="w-3.5 h-3.5 animate-spin" />
                                          : <SkipForward className="w-3.5 h-3.5" />}
                                        跳过
                                      </button>
                                    </>
                                  )}
                                  {!isCollection && item.status === 'paused' && !isLoginError && (kindKey === 'video' || kindKey === 'slides' || kindKey === 'material') && (
                                    <button
                                      onClick={() => void runAction(
                                        'play-course-' + item.id,
                                        async () => {
                                          await invoke('play_video_course', { courseId: item.id });
                                          await invoke('tick_video_queue');
                                        },
                                        `已开始播放《${item.title}》。`,
                                      )}
                                      disabled={busyKey !== null}
                                      className="px-3 py-1.5 rounded-md border border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300 text-xs font-semibold flex items-center gap-1.5 hover:bg-amber-500/20 disabled:opacity-50"
                                      title="立即播放本节课程并启动队列"
                                    >
                                      {busyKey === 'play-course-' + item.id ? (
                                        <Loader2 className="w-3.5 h-3.5 animate-spin" />
                                      ) : (
                                        <Play className="w-3.5 h-3.5 fill-current" />
                                      )}
                                      {kindKey === 'video' ? '继续播放' : '继续学习'}
                                    </button>
                                  )}
                                  {!isCollection && (item.status === 'skipped' || item.status === 'attention') && (kindKey === 'video' || kindKey === 'slides' || kindKey === 'material') && (
                                    <button
                                      onClick={() => void runAction(
                                        'retry-' + item.id,
                                        () => invoke('retry_video_course', { courseId: item.id }),
                                        '已按专题顺序重新加入队列；队列暂停时请点击开始队列。',
                                      )}
                                      className="px-3 py-1.5 rounded-md border border-indigo-500/25 bg-indigo-500/10 text-indigo-400 text-xs font-semibold hover:bg-indigo-500/20"
                                      title="重新加入待播放队列"
                                    >
                                      重试
                                    </button>
                                  )}
                                  {!isCollection && (item.status === 'opening' || item.status === 'playing') && <Loader2 className="w-4 h-4 animate-spin text-indigo-400" />}
                                  {item.status !== 'completed' && (
                                    <button
                                      onClick={() => void runAction(
                                        'complete-course-' + item.id,
                                        () => invoke('complete_video_course', { courseId: item.id }),
                                        isCollection ? '已将该目录下的所有子课程标记为已完成。' : '已将该课程直接标记为已完成。',
                                      )}
                                      disabled={busyKey === 'complete-course-' + item.id}
                                      className="p-1.5 rounded-md th-text-muted hover:text-emerald-400 th-hover-surface"
                                      title={isCollection ? '将目录下所有子课程标为已完成' : '直接标记为已完成（适用于已过期计划或线下课）'}
                                    >
                                      {busyKey === 'complete-course-' + item.id ? (
                                        <Loader2 className="w-3.5 h-3.5 animate-spin" />
                                      ) : (
                                        <CheckCircle2 className="w-4 h-4" />
                                      )}
                                    </button>
                                  )}
                                  {item.status === 'completed' && (
                                    <div className="flex items-center gap-1.5">
                                      <button
                                        onClick={() => void runAction(
                                          'reset-course-' + item.id,
                                          () => invoke('reset_video_course', { courseId: item.id }),
                                          isCollection ? '已将该目录下所有子课程重置为待播放。' : '已将该课程重置为待播放。',
                                        )}
                                        disabled={busyKey === 'reset-course-' + item.id}
                                        className="p-1.5 rounded-md th-text-muted hover:text-amber-400 th-hover-surface"
                                        title={isCollection ? '重置目录下所有子课程为待播放' : '重新学习（重置为待播放）'}
                                      >
                                        <Undo2 className={cx('w-3.5 h-3.5', busyKey === 'reset-course-' + item.id && 'animate-spin')} />
                                      </button>
                                      <CheckCircle2 className="w-5 h-5 text-emerald-400" />
                                    </div>
                                  )}
                                </div>
                              </div>
                              {isCollection && isColExpanded && children.length > 0 && (
                                <div className="border-b th-border">
                                  {children.map((child) => renderCourseRow(child, true))}
                                </div>
                              )}
                            </div>
                          );
                        };
                        return renderCourseRow(course, false);
                      })}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </section>

      {deleteConfirmTopic && (
        <div className="fixed inset-0 bg-black/60 backdrop-blur-sm z-50 flex items-center justify-center p-4">
          <div className="th-bg-card border th-border rounded-xl max-w-md w-full p-6 shadow-2xl animate-in fade-in zoom-in-95 duration-150">
            <h3 className="text-base font-bold th-text">移除专题确认</h3>
            <p className="text-sm th-text-muted mt-2 leading-relaxed">
              确定从管理台移除专题“<span className="th-text font-medium">{deleteConfirmTopic.title}</span>”吗？
            </p>
            <p className="text-xs th-text-faint mt-1">
              注意：仅从本工具管理台移除，平台的学习记录不会被删除。
            </p>
            <div className="mt-6 flex justify-end gap-3">
              <button
                onClick={() => setDeleteConfirmTopic(null)}
                className="px-4 py-2 rounded-lg border th-border th-bg-surface th-text-2 text-xs font-semibold th-hover-surface"
              >
                取消
              </button>
              <button
                onClick={() => {
                  const topicId = deleteConfirmTopic.id;
                  setDeleteConfirmTopic(null);
                  void runAction(
                    'remove-topic',
                    () => invoke('remove_video_topic', { topicId }),
                    '专题已从管理台移除。',
                  );
                }}
                className="px-4 py-2 rounded-lg bg-rose-600 hover:bg-rose-500 text-white text-xs font-semibold"
              >
                确认移除
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
