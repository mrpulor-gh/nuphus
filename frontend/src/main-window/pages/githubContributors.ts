/**
 * githubContributors.ts — GitHub 贡献者页数据（设置中心 · 管理组 / Ctrl+K「GitHub」）
 *
 * 数据来源（全部可在本仓库复核）：
 *   ① `CHANGELOG.md` —— 各版本段落里的 PR 号与改动描述；
 *   ② `README.md`「致谢」段 —— 贡献者 GitHub 用户名与主页链接；
 *   ③ `git log` —— `Merge PR #NN` 合并提交及其分支内提交作者（把 PR 归属到人）。
 *
 * 用户名可信度（均经 GitHub API `/users/<login>` 200 校验）：
 *   - yuansui486：README 致谢 #23 / #26 / #28 的链接用户名，且这些合并提交的作者名相同；
 *   - zhoupeiyu515-ui：README 致谢 #31 的链接用户名；#32 分支提交作者邮箱与 #31 完全一致（同一人）。
 *   - Steooenwolf-666：2026-09-28 经 `/contributors` API 确认该账号真实存在且已有 21 次提交，
 *     本轮 PR #67 / #70~#75 的作者均为该账号，头像 u/156271754——新增提交者，按发版铁律
 *     补入头像墙与轮次表。
 *   - ZYT-ZhangYunTao19941116：2026-10-28 经 `/contributors` API 确认已有 1 次提交；PR #114
 *     （`/pulls/114` merged_at 2026-10-25T01:29:51Z，merge d076d874）随 v1.1.1 发布，此前
 *     只记改动未记人，本轮按发版铁律补入头像墙与 1.1.1 轮次表。
 *   未收录 PR 归属：fouyzjl（#13~#19 / #20 轮次）——当时提交作者名无法确认为 GitHub 用户名，
 *   按「缺证不写」略去，宁缺勿造。2026-09-22 经 `/contributors` API 确认该账号真实存在
 *   且有 12 次提交，已并入头像墙（见 REPO_COMMITTERS）；轮次表内的贡献记录仍待
 *   CHANGELOG / README 出处再补，不凭印象回填。#79（0.2.23）已按同一出处补入。
 *   （2026-09-29 重跑该 API：fouyzjl 已增至 13 次提交。）
 *
 * `Unreleased` 轮次（#87 / #88 / #84）取证：2026-09-29 经 `/compare/v0.2.23...main` API
 * 确认该区间 ahead=27 / behind=0，并用 `/pulls?state=closed` 核对三个 PR 的 merged_at
 * 与作者（#87 01:49 与 #88 10:48 均 yuansui486，#84 10:53 为 zhoupeiyu515-ui），
 * 三者均能在 git log 找到 `Merge PR #NN` 合并提交。两位作者均已在既有轮次出现，
 * 非新提交者，故头像墙无需新增。该组随 v0.2.24 发行（tag 日期 2026-09-30，
 * 与 CHANGELOG `## [0.2.24] - 2026-09-30` 一致）；#91 同轮追加：2026-09-29 16:09
 * 经 `/issues/91/events` 确认 merged，作者 Steooenwolf-666 已在 0.2.23 轮次出现
 * （非新提交者），出处为 `Merge PR #91`（fb52f668）。
 *
 * `0.2.25` 轮次（零 PR）取证：2026-10-02 经 `/pulls?state=closed` API 核对，最后合并的 PR
 * 仍是 #91（2026-09-29，已收录于 0.2.24 轮次，非新提交者）；`git log v0.2.24..HEAD`
 * 区间 24 个提交全部为仓库所有者直推、零合并 PR。经大王指示，本轮的作者重要功能以
 * **commit 出处**补入（`pr: null` + `commit: 短 sha`，`/commit/<sha>` 可公开核对），
 * 不写 PR 号——无出处不写，宁缺勿造。
 *
 * `0.2.26` 轮次（零 PR）取证：2026-10-05 重跑 `/pulls?state=closed` API，最后合并的 PR 仍是
 * #91（2026-09-29，已收录于 0.2.24 轮次，非新提交者）；`/contributors` API 六个账号与提交数
 * 与 REPO_COMMITTERS 完全一致（头像墙无新增）。`git log v0.2.25..HEAD` 区间同样零合并 PR，
 * 全为仓库所有者直推。经大王指示（本轮无 PR），作者自己的重要功能继续以 **commit 出处**
 * 补入（`pr: null` + `commit: 短 sha`，`/commit/<sha>` 可公开核对），措辞对齐提交标题；
 * 纯格式 / lint 提交不收录。
 *
 * `0.2.27` 轮次（零 PR）取证：2026-10-10 经 `/pulls?state=closed` API 核对，v0.2.26（2026-10-05）
 * 之后无任何合并 PR（最后合并仍是 #91，2026-09-29，已收录，非新提交者）；`/contributors`
 * API 六账号与 REPO_COMMITTERS 一致，头像墙无新增。`git log v0.2.26..HEAD` 区间 38 个提交
 * 全为仓库所有者直推，按既定口径以 **commit 出处**收录重要功能（`pr: null` + `commit: 短 sha`）；
 * 纯格式 / lint / 发版杂务提交不收录。
 *
 * `0.2.28` 轮次取证：2026-10-12 经 `/pulls?state=closed` API 核对，v0.2.27（2026-10-10）之后
 * 唯一合并 PR 为 #104（zhoupeiyu515-ui，热门模型快捷 chip + 筛选框多关键词，2026-10-11 合并，
 * merge commit 3dc1dd4b）。`git log v0.2.27..HEAD` 区间
 * 其余提交全为仓库所有者直推，按既定口径以 **commit 出处**收录重要功能；纯格式 / lint /
 * 发版杂务提交不收录。历史轮次中的 #21 条目经所有者复核不属于本仓库贡献记录，已移除，
 * 不得回填。
 *
 * `0.2.29` 轮次取证：2026-10-15 经 `/pulls?state=closed` 与 `/compare/v0.2.28...main` API 核对，
 * v0.2.28（2026-10-12）之后唯一合并 PR 为 #105（zhoupeiyu515-ui，会话行 hover 重叠修复 +
 * ModelsPage 测试基线恢复，2026-10-14 合并，merge commit 4110640b；含 Zpy 署名的两个
 * squash 内 commit，同一账号）。zhoupeiyu515-ui 已在头像墙（v0.2.24 起收录），无新提交者。
 * 区间其余 42 个提交全为仓库所有者直推，按既定口径以 **commit 出处**收录重要功能；
 * 纯格式 / lint / 发版杂务提交不收录。
 *
 * `0.2.30` 轮次（零 PR）取证：2026-10-19 经 `/pulls?state=closed` API 核对，v0.2.29（2026-10-15）
 * 之后至 v0.2.30（2026-10-17）无任何合并 PR（最后合并仍是 #105，2026-10-14，已收录于 0.2.29
 * 轮次，非新提交者）；`git log v0.2.29..v0.2.30` 全为仓库所有者直推，按既定口径以 **commit 出处**
 * 收录重要功能（`pr: null` + `commit: 短 sha`）；纯格式 / lint / 发版杂务提交不收录。
 *
 * `0.2.31` 轮次取证：2026-10-19 经 `/pulls?state=closed` API 核对，v0.2.30 之后合并 #107
 * （ChatGPT 套餐登录与 Responses 推理，2026-10-18 23:19:33）与 #108（IPC 参数修复，同日
 * 23:19:17），作者均为 Steooenwolf-666；该账号已在 0.2.23 轮次收录，非新提交者，头像墙无新增。
 * 区间其余提交全为仓库所有者直推，按既定口径以 **commit 出处**收录重要功能；纯格式 / lint /
 * 发版杂务提交不收录。`/contributors` API 六个账号与既有列表一致。
 *
 * `1.0.0` 轮次（零 PR）取证：2026-10-22 经 `/pulls?state=closed` API 核对，v0.3.1（2026-10-21）
 * 之后无任何合并 PR（最后合并仍是 #108，2026-10-18，已收录于 0.2.31 轮次）；`/contributors`
 * API 六账号与 REPO_COMMITTERS 完全一致（78/24/13/4/1/1），头像墙无新增。区间提交全为仓库
 * 所有者直推，按既定口径以 **commit 出处** 收录重要功能；纯格式 / lint / 发版杂务提交不收录。
 *
 * `1.1.0` 轮次取证：2026-10-24 经 `/search/issues?q=is:pr+is:merged+merged:>=2026-10-22` API
 * 核对，v1.0.0（2026-10-22）之后合并 PR 共两个：#110（Steooenwolf-666，启动更新提醒 +
 * 任务期间延迟安装两个分支提交，2026-10-22 23:18 合并，merge commit 2a9e2f2a）与 #112
 * （zhoupeiyu515-ui，滑块 step=1 + 行内「恢复默认」，2026-10-24 06:04 合并，merge commit
 * 8c615e2e；分支提交 312bd64d 作者署名 Zpy，与 0.2.29 轮次备注的邮箱归属一致）。
 * 两位均非新提交者（前者自 0.2.23 轮次起在头像墙，后者见于 0.2.24/0.2.29 等轮次），
 * REPO_COMMITTERS 六账号无新增、头像墙不变。`git log v1.0.0..HEAD` 区间其余提交全为仓库
 * 所有者直推，按既定口径以 **commit 出处**收录重要功能；3ac9dbb9（oauth_callback 断言
 * 放宽）属测试基建、b951090f 为 1.0.0  latest.json 资产刷新，均不收录。
 *
 * `1.1.2` 轮次取证：2026-10-26，v1.1.1（2026-10-25）之后**零合并社区 PR**（最后合并仍为 #116/#115，
 * 已收录于 1.1.1 轮次，非新提交者）。按既有口径，本轮作者自己的重要功能以 **commit 出处**补入
 * （`pr: null` + 短 sha，`/commit/<sha>` 可公开核对）；纯格式 / lint 提交不收录。
 *
 * `1.1.1` 轮次取证：2026-10-25，v1.1.0（2026-10-24）之后合并 PR 共两个：#115
 * （zhoupeiyu515-ui，ego lite 外部 CDP 浏览器识别，merge a624a617）与 #116
 * （zhoupeiyu515-ui，切换主题后背景图残留，merge 8a13ffcf；合并后维护者补
 * df7dc1d2 释放过期解析的 blob URL）。作者已在 0.2.24 起收录于头像墙，非新
 * 提交者，REPO_COMMITTERS 无新增。维护者直推的核心修复按既定口径以 **commit
 * 出处**收录（d89e1f4 / ce29afb / 68abc7b），纯格式 / 杂务提交不收录。
 *
 * `1.3.0` 轮次取证：2026-11-04，v1.2.0（2026-10-31）之后经 GitHub
 * `/search/issues?q=is:pr+is:merged+merged:>=2026-10-31` 核对，区间内唯一合并 PR
 * 为 #121（zhoupeiyu515-ui，外观浮窗三处修复，merged_at 2026-11-04T07:34:29Z，
 * merge commit 8d753626，出处 `Merge PR #121`）。该作者自 0.2.24 轮次起已在头像墙
 * （u/296242118），**非新提交者，头像墙无新增**。`git log v1.2.0..HEAD` 区间其余
 * 提交全为仓库所有者直推，按既定口径以 **commit 出处**收录重要功能；08646b3d
 * （技能目录迁移）与 6488dcd3（Running pill 定位微调，与 e3a57788 同一项）
 * 不单独收录。
 *
 * ⛔ 新增记录前必须先在上面的三处找到出处并经所有者确认；不得凭印象补充贡献者或贡献内容。
 */

/** 本仓库主页（与 Ctrl+K 命令、旧筹备页使用同一地址） */
export const REPO_URL = 'https://github.com/mrpulor-gh/nuphus'

/** 贡献者主页 URL */
export const profileUrl = (user: string) => `https://github.com/${user}`

/**
 * GitHub 头像地址（圆形头像墙用）。
 *
 * ⚠️ 依赖两处放行，缺一即被拦成破图：
 *   1. CSP `img-src` 必须同时含 `https://github.com`（发起域）与
 *      `https://avatars.githubusercontent.com`（302 后的真实域）——见 src-tauri/tauri.conf.json；
 *   2. 网络可达。离线 / 被拦 / 404 时由同尺寸首字母色块兜底（见 GithubPage 头像墙），
 *      页面不会出现破图或空洞。
 */
export const avatarUrl = (user: string, size = 96) => `https://github.com/${user}.png?size=${size}`

/** PR 详情 URL */
export const pullUrl = (pr: number) => `${REPO_URL}/pull/${pr}`

/** 提交详情 URL（作者直推、无 PR 时的出处，`/commit/<sha>` 可公开核对） */
export const commitUrl = (sha: string) => `${REPO_URL}/commit/${sha}`

export interface GithubContribution {
  /** Pull Request 号（来自 `Merge PR #NN` 合并记录；作者直推提交无 PR，此时为 null） */
  pr: number | null
  /** 作者直推提交的短 sha（无 PR 时给出处，GitHub `/commit/<sha>` 可核对；有 PR 时可省略） */
  commit?: string | null
  /** 贡献内容（措辞对齐 CHANGELOG 段落 / README 致谢） */
  summary: string
}

/**
 * 贡献条目的出处徽标：有 PR 号显示 `#N` 指向 pull；作者直推提交显示短 sha 指向 commit。
 * 二者必有且仅有一（由数据契约测试钉住）。
 */
export const contributionRef = (item: GithubContribution): { label: string; url: string } =>
  item.pr !== null
    ? { label: `#${item.pr}`, url: pullUrl(item.pr) }
    : { label: String(item.commit ?? ''), url: commitUrl(item.commit ?? '') }

export interface GithubContributor {
  /** GitHub 用户名（主页 = https://github.com/<user>） */
  user: string
  contributions: GithubContribution[]
}

export interface GithubRound {
  /** 发布轮次：CHANGELOG 段落标题里的版本号；未发布轮次为 `Unreleased` */
  version: string
  /** 已发布日期（CHANGELOG 段落标题里的日期）；未发布轮次为 null */
  date: string | null
  contributors: GithubContributor[]
}

/** 轮次倒序（最新在前），轮内按贡献时间先后 */
export const CONTRIBUTOR_ROUNDS: GithubRound[] = [
  {
    version: '1.5.2',
    date: '2026-12-28',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '64b52e9a',
            summary:
              '定时任务恒从头执行，失败断点与「完成但含跳过」状态不再触发续跑；流式输出跨分片屏蔽工具调用 XML；对话输出 token 上限按模型窗口余量收紧',
          },
          {
            pr: null,
            commit: 'f88b6a48',
            summary: '修复窗口最小化后已拖拽面板（子任务面板 / 工作流运行弹窗）跳到应用左上角',
          },
        ],
      },
    ],
  },
  {
    version: '1.5.1',
    date: '2026-11-21',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '16fb53df',
            summary:
              '新增 TokenRhythm 供应商：内置 28 个对话模型，上下文窗口与能力取自官方模型目录',
          },
          {
            pr: null,
            commit: 'd763ab5e',
            summary:
              '模型能力补全视频输入 / 工具调用 / 强制推理，并随同步落盘，自定义中转站同样生效',
          },
          {
            pr: null,
            commit: 'c0a60243',
            summary: '修复移动端发送按钮需点两次：按下即受理，一次点击生效',
          },
          {
            pr: null,
            commit: '3e732777',
            summary: '工作流执行统计上报真实解码速度与首 token 延迟',
          },
          {
            pr: null,
            commit: 'a89a4a26',
            summary: '供应商显示名统一为官方品牌名并补齐图标',
          },
        ],
      },
    ],
  },
  {
    version: '1.5.0',
    date: '2026-11-16',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '0a618938',
            summary:
              '移动端支持推理强度选择：模型子页按服务商展示并保存 reasoning effort，后端模型投影与写入口与桌面端共用',
          },
          {
            pr: null,
            commit: '3dd837b3',
            summary:
              '移动端导航重构为底部 Tab（聊天 / 会话 / 设置），品牌区恢复纯展示，右侧抽屉与右滑关闭手势移除',
          },
          {
            pr: null,
            commit: '363955b6',
            summary:
              '移动端会话列表对齐桌面会话工作台：单行版式、模式单字母方块、行尾相对时间与当前徽标',
          },
          {
            pr: null,
            commit: 'e05885ce',
            summary:
              '修复移动端重开丢失执行过程：历史不再清空执行轨迹，并归一化后端 trace_items 字段名',
          },
          {
            pr: null,
            commit: '0ba437c3',
            summary:
              '移动端执行中重连恢复当前轮：后端在事件出口累积快照，/agent-status 下发 liveTurn 供流式气泡续写',
          },
          {
            pr: null,
            commit: 'ca27c1dd',
            summary: '移动端首 token 等待指示：一行不占消息身份的等待提示，气泡创建后自动消失',
          },
        ],
      },
    ],
  },
  {
    version: '1.4.0',
    date: '2026-11-09',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: 'cfbe3b6d',
            summary: '预览标注输入在 IME 组合期间保持稳定，不再被输入法打断',
          },
          {
            pr: null,
            commit: '4a494cdb',
            summary:
              '移动端默认无线局域网直连并支持自配服务端地址；官方中继线路下线，存量官方配置自动清理，异地访问转向自建 relay-server',
          },
          {
            pr: null,
            commit: '4c723e11',
            summary:
              'refine 运行相互隔离：结构上杜绝嵌套自触发，refine 不再受上下文预算硬停与会话收尾钩子约束',
          },
          {
            pr: null,
            commit: 'eca8792a',
            summary:
              '临时对话失败轮从会话历史补录已执行步骤，模型错误按余额/鉴权/限流等七类归因并给可操作提示与诊断视图',
          },
          {
            pr: null,
            commit: '3373290e',
            summary: '工作流新增图像产物列表（<capture>_files 按生成顺序）与本地视频首帧输入',
          },
          {
            pr: null,
            commit: 'f628a445',
            summary:
              '截屏芯片/胶囊/历史图可复制文件路径，文件菜单新增「另存为…」持久导出（copy_file_as）',
          },
          {
            pr: null,
            commit: '511b8dac',
            summary:
              '无 key 本地 provider 的可用判定统一（8 处重复判定收敛），本地模型的发送、启动绑定、模型切换与工作流注入全部恢复',
          },
          {
            pr: null,
            commit: 'fca4aa4e',
            summary:
              '语音输入按钮重做：voice-note 录音胶囊（红点+计时+滚动波形）+ 聆听中左滑取消，STT 引擎接线不变',
          },
        ],
      },
    ],
  },
  {
    version: '1.3.0',
    date: '2026-11-04',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '8c28fbcb',
            summary:
              '工作流新增 model 步骤（单次文本/图像/视频生成），并修掉画布拖拽插入提示偏移、legacy 无 id 步骤仍可编辑、管道引用解析回落与 V10 遮蔽误报',
          },
          {
            pr: null,
            commit: 'a0a28836',
            summary: 'ctx 弹窗不再渲染假的「缓存命中 0%」：分子分母都需真实读数，无读数整行不渲染',
          },
          {
            pr: null,
            commit: 'f828db0c',
            summary:
              '临时伙伴并行协作契约与临时对话（Side Chat）：进程级并行状态互通、桌面观察态工具面、8MB 分块落盘与 generation 协议拆分',
          },
          {
            pr: null,
            commit: 'b5351957',
            summary: '工作区巡检脚本：git 卫生/会话垃圾/ignore 审计/凭证扫描四段，退出码即闸门',
          },
          {
            pr: null,
            commit: '7fc33394',
            summary:
              '临时对话在途态以后端 slot.running 为权威：派发起点置位、BUSY 降级追加、面板 memo 隔断重渲染',
          },
          {
            pr: null,
            commit: '36d50ffa',
            summary: 'L2 Leader 提示词四层重构，标题下给出仲裁链，「提倡鼓励」提入判定闸门',
          },
          {
            pr: null,
            commit: 'e3a57788',
            summary: '临时对话消息区左下角新增流式 Running 指示器，仅在真实在途时出现',
          },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 121,
            summary:
              '外观浮窗三处修复：新建主题不再继承上一份背景图、消息气泡默认 60% 半透明、改名框随浮窗展开拿回焦点',
          },
        ],
      },
    ],
  },
  {
    version: '1.2.0',
    date: '2026-10-31',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: 'df85465e',
            summary:
              '图片输入按视觉策略分流：不读图的主模型走路径注入与占位提示，引用栏与气泡同源，策略变更后自动重查',
          },
          {
            pr: null,
            commit: '16a4d366',
            summary: '提炼提示词改为正向表述：保留有证据的结论与决策，未验证内容必须标注',
          },
          {
            pr: null,
            commit: '64844caa',
            summary:
              '轮次步数 / 提炼阈值 / 模型绑定三处 ctx 口径统一（官方 input+output），Exec 与 Leader 工具计数共享；历史恢复后重建执行态与占用（86a08180）',
          },
          {
            pr: null,
            commit: 'a117da24',
            summary: '外壳输出排空改为有截止等待，修复子进程句柄继承导致的工具调用挂死',
          },
          {
            pr: null,
            commit: 'd0f11805',
            summary: '修复自定义 NSIS 模板编译错误（StrFunc / REGVIEW），安装向导简化为三步',
          },
          {
            pr: null,
            commit: '80fa0336',
            summary: 'Exec 模型绑定带上 provider 实例，修复多实例同名模型串绑',
          },
          {
            pr: null,
            commit: 'becf873e',
            summary:
              '输出预算改取上游上报上限、移除 8192 兜底；采集上限并记录来源，按上下文窗口余量 clamp',
          },
          {
            pr: null,
            commit: 'cb9f9b76',
            summary:
              '序列化层保证 tool_result 紧跟其 tool_use，修复 Anthropic 与严格 OpenAI 兼容端点的 400',
          },
          {
            pr: null,
            commit: 'e70ec7c2',
            summary:
              'token 显示统一：紧凑口径保留两位小数（1,048,576 → 1.05M），模型页与行内编辑使用真实 tokens',
          },
          {
            pr: null,
            commit: 'ab2d07b6',
            summary: '执行状态指示换成去边框均衡器（双竖相位错开），无动画时保留不等高姿态',
          },
        ],
      },
    ],
  },
  {
    version: '1.1.4',
    date: '2026-10-28',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '9aabf21b',
            summary:
              '上下文窗口统一口径与 Exec 上下文守护：连接即写回窗口、中转段参与目录匹配、未知窗口不再伪造 128K；工具依赖表改编译期内嵌；Anthropic 端点图片消息转原生块',
          },
          {
            pr: null,
            commit: 'b70acbc9',
            summary: '帮助页新增模型连接问题速查表（现象 / 原因 / 处理三列，不暴露内部错误码）',
          },
          {
            pr: null,
            commit: '0f8ac235',
            summary: '云端 Leader 提炼墙钟预算 90s → 180s（桌面兜底复位与手机端超时口径同步）',
          },
        ],
      },
    ],
  },
  {
    version: '1.1.3',
    date: '2026-10-28',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: 'd453f4bd',
            summary:
              '通用设置页与键盘体验：语言/字号/关闭行为/HUD 与置前开关集中一处；快捷键弹窗支持全局热键捕获重绑（冲突检测 + 运行时重注册）',
          },
          {
            pr: null,
            commit: '6aee73b7',
            summary:
              '上下文窗口显示修复：启动装载按「提供商 + 模型 id」双字段绑定解析（同名模型跨段不再被段序盲选，分母恢复显示）',
          },
          {
            pr: null,
            commit: 'fc0a5c0a',
            summary:
              '更新内容预览：更新提示条新增「更新内容」入口，安装前查看该版本改动明细（发布流程同步写入更新元数据）',
          },
          {
            pr: null,
            commit: 'c02c2749',
            summary:
              '官网入口：设置中心「官网与 GitHub」更名并加链接；标题栏弹层新增「官网」（首位）与「当前版本（v…）」显示',
          },
          {
            pr: null,
            commit: 'cd628c73',
            summary: '自动提炼上限 2 → 10：长任务后段不再出现「超线却只剩劝导」',
          },
        ],
      },
    ],
  },
  {
    version: '1.1.2',
    date: '2026-10-26',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '9d692ce9',
            summary:
              'Exec 执行指示器：聊天区左上角常驻头像，执行中边缘弧环绕、点击直达执行追踪面板、60 秒无新派发向左退场',
          },
          {
            pr: null,
            commit: 'e74c39c1',
            summary:
              'HUD 叠加窗口真透明（建窗关闭窗口阴影 + WebView2 底色置全透明，圆角与透明首次真正生效）',
          },
          {
            pr: null,
            commit: '7f9e975f',
            summary:
              'HUD 交互与显示修复（告警措辞改安抚、忍耐态保持动作标题可见、仲裁显示不被 shell 标题覆盖）',
          },
          {
            pr: null,
            commit: '325dce84',
            summary:
              '系统预设主题下背景图不透明度默认 0（#117：残留路径不再凭空点亮，选了图仍可见）',
          },
        ],
      },
    ],
  },
  {
    version: '1.1.1',
    date: '2026-10-25',
    contributors: [
      {
        user: 'ZYT-ZhangYunTao19941116',
        contributions: [
          {
            pr: 114,
            summary:
              '知识库检索按关键词拆分并采用严格 AND 语义：多关键词须全部命中，单关键词行为与此前的包含匹配一致',
          },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 115,
            summary: 'ego lite 外部 CDP 浏览器识别（ego.exe 精确匹配 + 名称推断 + 双安装路径覆盖）',
          },
          {
            pr: 116,
            summary:
              '切换主题后背景图残留修复（预设卡无条件回退 + 异步解析序号守卫 + HUD 快捷切主题回退）',
          },
        ],
      },
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: 'd89e1f4',
            summary: 'refine 上下文压缩回归修复（accumulate_distill 恢复对话全清）',
          },
          {
            pr: null,
            commit: 'ce29afb',
            summary: '85% 硬止损恢复为最后兜底 + 提炼轮代码级禁工具 + 上下文超限自救',
          },
          {
            pr: null,
            commit: '68abc7b',
            summary: '提炼后重建 L1 提示词缓存，记忆索引与最新摘要同步',
          },
        ],
      },
    ],
  },
  {
    version: '1.1.0',
    date: '2026-10-24',
    contributors: [
      {
        user: 'Steooenwolf-666',
        contributions: [
          {
            pr: 110,
            summary:
              '启动自动检查新版本并提示用户点击更新（顶部提示条 + 手动更新页共用状态，任务执行期间延迟安装）',
          },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 112,
            summary:
              '外观滑块步进改 1% + 每个参数行内「恢复默认」（只回退未保存草稿，不碰已保存主题）',
          },
        ],
      },
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '5f5e993b',
            summary: 'HUD 更新按全局 seq 排序，live 计时不设上限',
          },
          {
            pr: null,
            commit: '2f36f3ca',
            summary: '单实例守卫：重复启动唤醒主窗，不再双进程/双托盘/门铃抢占',
          },
          {
            pr: null,
            commit: '198b91b6',
            summary: 'minimax/qwen 默认路由到官方 Anthropic 兼容端点',
          },
          {
            pr: null,
            commit: 'b8e65c86',
            summary:
              'HUD 优先级仲裁、聊天消息底部动作同行布局与代码块复制、执行中动效平滑化、WorkAgent 跨迭代换行',
          },
          {
            pr: null,
            commit: '7e457500',
            summary: '恢复默认后草稿等值基线即清空（消除假未保存态）；外观浮窗右让位 55px',
          },
          {
            pr: null,
            commit: '59014f0a',
            summary: '工具条 dock 移入 chat-area 栈叠上下文，不再压住右锚定浮层',
          },
        ],
      },
    ],
  },
  {
    version: '1.0.0',
    date: '2026-10-22',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: 'eaa2c8c8',
            summary:
              '拆除界面判死架构：心跳判死 / 看门狗恢复阶梯 / eval 探针全部移除，保留日志限流与主线程停摆日志',
          },
          {
            pr: null,
            commit: '7af7a6cb',
            summary: 'ReAct 循环轮中增量快照：执行中崩溃最多丢当前迭代增量，不再吞整个对话',
          },
          {
            pr: null,
            commit: 'ab5c73e6',
            summary:
              'system_shell 超时默认保留进程（杀仅限显式 background:false），长命令不再腰斩重跑',
          },
          {
            pr: null,
            commit: '8b100bc2',
            summary:
              '消息元数据条常驻：动作按钮执行完成才显示，耗时 / 步数实时可见 + 执行中旋转指示',
          },
          {
            pr: null,
            commit: '6c042c9e',
            summary: '后台任务入口执行光影与 hover 提示，标题补耗时小字',
          },
          {
            pr: null,
            commit: '03f9209b',
            summary: '执行中耐心提示（验证/构建/测试中）超过 60s 显示、完成即消（渐变流光）',
          },
        ],
      },
    ],
  },
  {
    version: '0.3.1',
    date: '2026-10-21',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '9835fe2e',
            summary: '预览 URL 保持目录边界',
          },
          {
            pr: null,
            commit: '39e0e12b',
            summary: '分项目原则：通用原则全局适用，项目原则按当前项目路径过滤，异项目不泄露',
          },
          {
            pr: null,
            commit: 'a7828be3',
            summary:
              '执行中上下文预算防溢出（分档强制线 75%/80%，大窗口默认 50% 可调 50%~80%）+ refine 落地为整体替换（历史全弃、摘要成唯一记忆）',
          },
          {
            pr: null,
            commit: 'bf82e1a8',
            summary: 'Refine 折叠区（小巧占位点击展开）+ turn-rail refine 分界线过滤',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.31',
    date: '2026-10-19',
    contributors: [
      {
        user: 'Steooenwolf-666',
        contributions: [
          {
            pr: 107,
            summary:
              'ChatGPT 套餐登录与 Responses 推理：通用 OAuth、凭据安全存储、逐模型协议路由与请求约束',
          },
          {
            pr: 108,
            summary: '修复执行点评、内联配置与新会话的 IPC 参数（顶层统一 camelCase）',
          },
        ],
      },
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '44bbaf62',
            summary:
              'StepFun 接入：API Key 与 Step Plan 双通道，step-5-preview / 3.7-flash / 3.5-flash',
          },
          {
            pr: null,
            commit: '9306f969',
            summary: '更新检查优先走 dl.nuphus.com，自建线路国内外可达并保留三级兜底',
          },
          {
            pr: null,
            commit: 'b17927b1',
            summary: '更新检查 10s / 下载 600s 兜底超时，连续 10s 无进度给出停滞提示',
          },
          {
            pr: null,
            commit: '3124171e',
            summary: '退出持久化转后台，8s 看门狗兜底；判死前用 eval 探针确认渲染进程存活',
          },
          {
            pr: null,
            commit: '956ab3ae',
            summary: '日志折叠计数按 sink 隔离，文件与 stderr 不再互相抢首条',
          },
          {
            pr: null,
            commit: '28e7af16',
            summary: '图片预览 portal 到 body 层级置顶，浏览器按钮打开官网，走秒保持可见',
          },
          {
            pr: null,
            commit: 'f1cc4760',
            summary: '心跳回归主线程节奏，撤销 Worker 探针（invoke 依赖 window）',
          },
          {
            pr: null,
            commit: '033f5731',
            summary: '视觉模型与 provider 成对解析，修复同名模型跨段盲选导致的 401',
          },
          {
            pr: null,
            commit: '35f7ebea',
            summary: '工具栏取消固定后恢复自动隐藏计时',
          },
          {
            pr: null,
            commit: '76f4ca98',
            summary:
              '图标链补全：1024 PNG / 32px ICO 首层 / 11 块 ICNS，安装后刷新资源管理器图标缓存',
          },
          {
            pr: null,
            commit: '1b7dd373',
            summary: '低内存机器 release 构建兜底：16MiB 栈、opt-level 2 与 codegen-units 32',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.30',
    date: '2026-10-17',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '5c545265',
            summary: '网页搜索源可切换官方 Search / Fetch，失败或限流时降级到内置免费源',
          },
          {
            pr: null,
            commit: 'da653a0c',
            summary: '模型设置新增独立「网页搜索源」页，按服务商段绑定',
          },
          {
            pr: null,
            commit: 'ef920435',
            summary: 'system_shell 超过 300s 自动转后台，进程树与输出保留',
          },
          {
            pr: null,
            commit: '1ca4d7ea',
            summary: '框选 / 取色增加放大镜与方向键微调（Shift 十倍速）',
          },
          {
            pr: null,
            commit: '3c1bec6d',
            summary: '取色工具可直接从屏幕取字体颜色',
          },
          {
            pr: null,
            commit: 'bb2b08db',
            summary: '桌面工具条全局 Ctrl+1/2/3 热键',
          },
          {
            pr: null,
            commit: '2fa28b8a',
            summary: 'MCP 读取机器本地 servers.local.yaml 并合并仓库配置',
          },
          {
            pr: null,
            commit: 'fcc11f8b',
            summary: '视觉工具改用内存帧并新增 wait_for',
          },
          {
            pr: null,
            commit: 'f90df0b1',
            summary: '执行追踪展开思考支持视口锚定折叠',
          },
          {
            pr: null,
            commit: '5560ccc2',
            summary: '定时调度放开界面类步骤，改按「是否会停下来等人」判定',
          },
          {
            pr: null,
            commit: 'e57a0216',
            summary: '所有 Tauri 命令移出主线程，数据库连接池不再阻塞',
          },
          {
            pr: null,
            commit: '99480720',
            summary: '主 webview 死亡自愈：自动重载 + 原生恢复对话框',
          },
          {
            pr: null,
            commit: '6508fb39',
            summary: '发布资产下载自动选择最快镜像节点',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.29',
    date: '2026-10-15',
    contributors: [
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 105,
            summary:
              '修复会话行 hover 动画标签重叠、按钮误触，并恢复 ModelsPage 测试基线（补 mock 缺失的 getVisionResolution）',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.28',
    date: '2026-10-12',
    contributors: [
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 104,
            summary: '热门模型快捷 chip + 筛选框多关键词（空格 OR）',
          },
        ],
      },
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: 'e7c14c26',
            summary: '流式错误体截断改字符边界安全，修复中文错误响应打死 IPC 的 panic',
          },
          {
            pr: null,
            commit: '68c7f424',
            summary: 'webview 假死可检测、可降级、可恢复——界面失联不再静默刷屏',
          },
          {
            pr: null,
            commit: 'bc4d7a32',
            summary: '死循环守卫分级：3 次重复预警不拦截，5 次失败终止并说明原因',
          },
          {
            pr: null,
            commit: '2e3bc511',
            summary:
              '后台任务生命周期闭环：超时按 background 显式声明分流，看门狗强杀超期，退出必清算',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.27',
    date: '2026-10-10',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '592fdef3',
            summary: '简白主题按浅色手法重构，清除深色语义残留',
          },
          {
            pr: null,
            commit: '93656dbc',
            summary: 'HTML 预览标注闭环：框选批注回流为结构化引用，按引用定向修改页面',
          },
          {
            pr: null,
            commit: '8bf6d758',
            summary: '应用图标反色为白底黑体，修正 ICO 帧行序',
          },
          {
            pr: null,
            commit: '0241e52b',
            summary: '修 CDP 浏览器入口唤不起：runtime 死锁 + 连接死亡后不自愈',
          },
          {
            pr: null,
            commit: '919dc5c1',
            summary: '执行追踪默认只渲染最近 40 条，上百步不再掉帧',
          },
          {
            pr: null,
            commit: 'ea3c23a8',
            summary: 'web_extract 补齐 SSRF 守卫，收紧为公网抓取策略',
          },
          {
            pr: null,
            commit: '2ba36240',
            summary: '后台任务账本与中断汇报闭环：跨调用子进程可查可结束，中断如实结算汇报',
          },
          {
            pr: null,
            commit: '78854529',
            summary: '外链统一进 Agent 浏览器，冷启动预检提速（6s → 0.9s）',
          },
          {
            pr: null,
            commit: '28e7d28d',
            summary: '桌面工具条改右侧常驻按钮列，撤 Ctrl+U 与扳手菜单',
          },
          {
            pr: null,
            commit: '390ae68f',
            summary: '输入法组词态守卫，Enter 选词不再误发',
          },
          {
            pr: null,
            commit: '53ef4098',
            summary: '执行追踪按步折叠与滚动锚点补偿，折叠 / 下拉 / 贴底不再打架',
          },
          {
            pr: null,
            commit: 'cd416661',
            summary: '增强模式改只读状态行，迁入推理强度弹窗',
          },
          {
            pr: null,
            commit: 'e0d3f368',
            summary: '贴底跟随改手势判定，内容增长永不抢控制',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.26',
    date: '2026-10-05',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '0675b9e8',
            summary: 'npm 发布与 git hooks 脚本补 UTF-8 BOM：PS 5.1 按 GBK 误读吞字符致解析失败',
          },
          {
            pr: null,
            commit: 'd099408f',
            summary: 'Gitee 同步脚本 native 调用统一降 EAP：git stderr 通知不再炸流水线误判失败',
          },
          {
            pr: null,
            commit: '0b51ce50',
            summary: '新增 fetch-release-asset.ps1：发布资产预下载与 sha256 对账固化',
          },
          {
            pr: null,
            commit: '0b1abc05',
            summary: '截图管线改 PNG 单次写入、OCR 引擎进程级共享、dev profile 调优',
          },
          {
            pr: null,
            commit: 'c7054b53',
            summary:
              '原生遮罩截图链路接入桌面工具栏五模式：冻结帧 + hover 跟窗框选 + 8 节点 + 单点拾取',
          },
          {
            pr: null,
            commit: '20cb116e',
            summary: '用户资源内容寻址去重：同字节文件不再重复落盘',
          },
          {
            pr: null,
            commit: 'a8824397',
            summary: 'OCR 工具改名「字典」，登记应用按钮补图标与文字',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.25',
    date: '2026-10-02',
    contributors: [
      {
        user: 'mrpulor-gh',
        contributions: [
          {
            pr: null,
            commit: '019859cb',
            summary:
              'Gitee 国内下载点落地：更新入口扩为 GitHub / 镜像 / Gitee raw 三路，任一失败自动回落',
          },
          {
            pr: null,
            commit: 'cc545ca1',
            summary: '模型身份二元组化：以「服务商段 + 模型 id」成对解析绑定，同 id 跨段不再串台',
          },
          {
            pr: null,
            commit: '77aad176',
            summary:
              'refine 按上下文窗口分档重构：大窗口强制线 50%–80% 可调（默认 50%），提示线与强制线分离',
          },
          {
            pr: null,
            commit: 'df0937fc',
            summary:
              'refine 全链路审计修复：越线后真实触发提炼、切换模型作废过期提示、失败重试兜底',
          },
          {
            pr: null,
            commit: 'dc94f6b9',
            summary:
              '轮次元数据改后端单一来源：耗时/步数从执行启动起算、刷新不归零，上下文占用取 API 官方口径',
          },
          {
            pr: null,
            commit: '1f5c823d',
            summary: '会话台按项目限容：镜像改为每项目 10 条，不再挤掉其它项目的会话记录',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.24',
    date: '2026-09-30',
    contributors: [
      {
        user: 'yuansui486',
        contributions: [
          {
            pr: 87,
            summary: '修复外部数据点的 Markdown 渲染（MarkdownInline 导出供复用）',
          },
          {
            pr: 88,
            summary: '明确模型连接成功反馈，并把模型能力探测移到后台不再阻塞切换',
          },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 84,
            summary: '补 mobile server / relay 威胁模型与已接受限制，写入 SECURITY.md',
          },
        ],
      },
      {
        user: 'Steooenwolf-666',
        contributions: [
          {
            pr: 91,
            summary: '外部 Agent 投递序列正确传递桌面输入与提交快捷键的失败',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.23',
    date: '2026-09-28',
    contributors: [
      {
        user: 'Steooenwolf-666',
        contributions: [
          { pr: 67, summary: '保留重新编辑时每月 29–31 日的定时规则' },
          { pr: 70, summary: '手机端图片解码失败时显示原始路径' },
          { pr: 71, summary: '修正移动画布步骤时的循环变量作用域判断' },
          { pr: 72, summary: '稳定画布草稿与会话快照测试' },
          { pr: 73, summary: '保护外部 Agent 任务状态并支持最近上报报告预览' },
          { pr: 74, summary: '工作流新增非敏感运行参数方案' },
          { pr: 75, summary: '手机端支持失败图片就地重新加载' },
        ],
      },
      {
        user: 'fouyzjl',
        contributions: [
          { pr: 79, summary: 'switch_model 持久化 base_url，修复"改了调用地址又回退"' },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 80,
            summary: '会话工作台启动只展开上次对话所在文件夹，并修好子菜单被抽屉裁切',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.22',
    date: '2026-09-26',
    contributors: [
      {
        user: 'yuansui486',
        contributions: [
          {
            pr: 65,
            summary: '完善工作流节点调试、运行证据与画布编辑体验',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.21',
    date: '2026-09-25',
    contributors: [
      {
        user: 'yuansui486',
        contributions: [
          {
            pr: 58,
            summary: '完善跨平台桌面执行可靠性与工作流进度沟通',
          },
          {
            pr: 59,
            summary: '修复画布工作台窗口拖动并增加原型明暗切换',
          },
          {
            pr: 61,
            summary: '优化工作流节点表单、变量选择与画布布局',
          },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 63,
            summary: '增强判断模型 API Key 行增加 TypeSafe 控制台外链',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.20',
    date: '2026-09-24',
    contributors: [
      {
        user: 'yuansui486',
        contributions: [
          {
            pr: 56,
            summary: '完善跨平台目标绑定、语义观察与稳定回放',
          },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 57,
            summary: '手机端可查看电脑本地图片：新增 /file 端点与内联渲染',
          },
        ],
      },
    ],
  },
  {
    version: '0.2.19',
    date: '2026-09-23',
    contributors: [
      {
        user: 'yuansui486',
        contributions: [
          {
            pr: 52,
            summary: 'UIA/Accessibility 语义桌面自动化基础层：语义观察、有限候选与执行前后复核',
          },
          { pr: 54, summary: '增强判断模型：独立配置 + 从本地有限候选中做结构化选择' },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [{ pr: 50, summary: '日志轮转加固：改名失败不再丢历史' }],
      },
    ],
  },
  {
    version: '0.2.18',
    date: '2026-09-22',
    contributors: [
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          { pr: 43, summary: '会话台「当前」标记归位到会话行，去掉新建对话行加号，弹窗标题可留空' },
          { pr: 44, summary: '创建项目弹窗：在目标文件夹下生成草稿对话，移除项目中心' },
          { pr: 45, summary: '历史会话按项目标签精确匹配，回填归属路径' },
          { pr: 46, summary: 'Ctrl/Cmd+Enter 改为换行，发送只保留 Enter' },
          { pr: 47, summary: '主窗口与启动窗口四角改用系统圆角' },
          { pr: 48, summary: '菜单 / 抽屉「外点关闭」改捕获阶段 pointerdown，白名单收窄' },
        ],
      },
      {
        user: 'yuansui486',
        contributions: [
          { pr: 40, summary: '修复未初始化工作流会话的当前状态显示' },
          { pr: 42, summary: '工作流外部输入、定时任务与运行回放' },
        ],
      },
    ],
  },
  {
    version: '0.2.17',
    date: '2026-09-21',
    contributors: [
      {
        user: 'zhoupeiyu515-ui',
        contributions: [
          {
            pr: 32,
            summary: '设置中心（左导航 + 右内容）：居中弹窗、宿主分流、焦点陷阱与快捷键守卫',
          },
          { pr: 35, summary: '会话归属项目文件夹（后端）：归属落库、分组建模与偏好下发' },
          { pr: 36, summary: 'main 守卫工作流：push main 时检查 fmt / tsc / prettier' },
          { pr: 37, summary: '外部 Agent 契约补红线：不得擅自改动目标仓库的 git 历史' },
          {
            pr: 38,
            summary: '会话工作台按项目文件夹分组（前端）：分组渲染、整理/排序/恢复菜单、移动端同步',
          },
          { pr: 39, summary: '派发基线审计：记录工作区 HEAD，完工比对未派发提交' },
        ],
      },
      {
        user: 'yuansui486',
        contributions: [
          { pr: 33, summary: '内置浏览器：规避 CDP 运行期特征检测，并改进 Chrome 启动诊断' },
          { pr: 34, summary: '修复 Windows 浅色主题下主窗口黑边' },
        ],
      },
    ],
  },
  {
    version: '0.2.16',
    date: '2026-09-19',
    contributors: [
      {
        user: 'yuansui486',
        contributions: [
          { pr: 23, summary: 'macOS 系统权限检查与引导、Windows 工作流脚本子进程窗口隐藏' },
          { pr: 26, summary: 'macOS 麦克风权限改为被动查询' },
          {
            pr: 28,
            summary:
              '会话交互与文件路径识别：同行混排 Windows 路径丢失、裸域名误报、路径徽标复制语义、滚轮节流',
          },
        ],
      },
      {
        user: 'zhoupeiyu515-ui',
        contributions: [{ pr: 31, summary: 'DeepSeek 内置模型清单对齐官方 API' }],
      },
    ],
  },
  {
    version: '0.2.15',
    date: '2026-09-16',
    contributors: [
      {
        user: 'yuansui486',
        contributions: [
          {
            pr: 20,
            summary: '自定义服务商 API 接入点补齐，修复同名模型路由与视觉模型—Provider 绑定',
          },
        ],
      },
    ],
  },
]

/**
 * 仓库全部贡献者（GitHub `/contributors` API 快照，2026-10-28 拉取，按提交数降序）。
 *
 * 与 CONTRIBUTOR_ROUNDS 互补，二者取并集才是完整的「历史贡献者」：
 *   - 轮次表按 **PR 归属**记录（覆盖 GitHub 未把 commit 关联到账号的人）；
 *   - 本表按 **commit 作者**记录（覆盖没有 PR 记录的提交，如 fouyzjl 的 13 次提交）。
 *
 * 两表可能重复（同一人既有 PR 也有直推 commit），头像墙去重由 ALL_CONTRIBUTORS 负责。
 *
 * ⛔ 更新本表必须重跑（禁止凭印象增删）：
 *   curl -H 'Accept: application/vnd.github+json' \
 *     'https://api.github.com/repos/mrpulor-gh/nuphus/contributors?per_page=100'
 */
export const REPO_COMMITTERS: string[] = [
  'yuansui486', // 78 commits（2026-10-28 API）
  'Steooenwolf-666', // 26 commits（2026-10-28 API）
  'fouyzjl', // 13 commits（2026-10-28 API）
  'mrpulor-gh', // 7 commits（2026-10-28 API；仓库所有者）
  'zhoupeiyu515-ui', // 3 commits（2026-10-28 API）
  'ZYT-ZhangYunTao19941116', // 1 commit（2026-10-28 API；v1.1.1 轮次 PR #114 作者）
  'jiangdingwei123-afk', // 1 commit（main 上的 80a2e053）
]

/**
 * 历史贡献者（跨来源去重）：先按提交数降序的 API 名单，再补轮次表里 API 未覆盖的人。
 * 用于页头头像墙：一眼可见「有多少人参与过」，不必逐轮次读下去。
 * 放在 CONTRIBUTOR_ROUNDS / REPO_COMMITTERS 之后：模块级 IIFE 会立刻求值，写在前面会撞上 TDZ。
 */
export const ALL_CONTRIBUTORS: string[] = (() => {
  const seen = new Set<string>()
  const out: string[] = []
  const push = (user: string) => {
    if (seen.has(user)) return
    seen.add(user)
    out.push(user)
  }
  for (const user of REPO_COMMITTERS) push(user)
  for (const round of CONTRIBUTOR_ROUNDS) {
    for (const c of round.contributors) push(c.user)
  }
  return out
})()
