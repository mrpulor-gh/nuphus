/**
 * ExternalControlPage — 外部控制模块
 *
 * 功能：
 * 1. 显示当前连接配置（IP / 端口 / 令牌提示）
 * 2. 绑定地址配置（0.0.0.0 / 127.0.0.1）
 * 3. CLI 下载指引
 * 4. 连接测试
 *
 * 外部 Agent 通过 nuphus-cli 或 HTTP API 调用 /handoff/instruct 注入指令。
 */

import { useEffect, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { Button } from '../../ui/Button'
import { IconCopy, IconCheck, IconShield, IconDownload } from '../../ui/Icons'

interface HandoffConfig {
  bind_addr: string
  port: number
  token_hint: string
  instruct_enabled: boolean
}

export function ExternalControlPage() {
  const [config, setConfig] = useState<HandoffConfig | null>(null)
  const [loading, setLoading] = useState(true)
  const [copied, setCopied] = useState(false)
  const [testResult, setTestResult] = useState<string | null>(null)
  const [downloading, setDownloading] = useState(false)
  const [downloadPath, setDownloadPath] = useState<string | null>(null)

  useEffect(() => {
    fetchConfig()
  }, [])

  const fetchConfig = async () => {
    setLoading(true)
    try {
      const port = await invoke<number>('get_handoff_port')
      // 通过 HTTP 获取配置（handoff_server 的 /handoff/config 端点）
      const resp = await fetch(`http://${config?.bind_addr || '127.0.0.1'}:${port}/handoff/config`)
      if (resp.ok) {
        const data = await resp.json()
        setConfig(data)
      }
    } catch {
      // 降级：直接显示端口
      try {
        const port = await invoke<number>('get_handoff_port')
        setConfig({
          bind_addr: '0.0.0.0',
          port,
          token_hint: '从设置页获取',
          instruct_enabled: true,
        })
      } catch {
        setConfig(null)
      }
    } finally {
      setLoading(false)
    }
  }

  const copyConnectionInfo = () => {
    if (!config) return
    const info = `${config.bind_addr}:${config.port}`
    navigator.clipboard?.writeText(info)
    setCopied(true)
    setTimeout(() => setCopied(false), 2000)
  }

  const handleDownloadCli = async () => {
    setDownloading(true)
    setDownloadPath(null)
    try {
      const path = await invoke<string>('download_cli_zip')
      setDownloadPath(path)
    } catch (e) {
      setDownloadPath(`下载失败: ${e}`)
    } finally {
      setDownloading(false)
    }
  }

  const testConnection = async () => {
    if (!config) return
    setTestResult('测试中…')
    try {
      const resp = await fetch(`http://${config.bind_addr}:${config.port}/handoff/health`, {
        signal: AbortSignal.timeout(5000),
      })
      if (resp.ok) {
        setTestResult('✅ 连接正常')
      } else {
        setTestResult(`❌ HTTP ${resp.status}`)
      }
    } catch {
      setTestResult('❌ 连接失败')
    }
  }

  if (loading) {
    return <div className="external-control-page">加载中…</div>
  }

  if (!config) {
    return <div className="external-control-page">无法获取连接配置</div>
  }

  return (
    <div className="external-control-page">
      {/* ── 连接配置 ── */}
      <section className="external-control-section">
        <h3>连接配置</h3>
        <div className="external-control-info-grid">
          <div className="info-row">
            <span className="info-label">地址</span>
            <span className="info-value">
              {config.bind_addr}:{config.port}
              <button className="copy-btn" onClick={copyConnectionInfo} title="复制">
                {copied ? <IconCheck size={14} /> : <IconCopy size={14} />}
              </button>
            </span>
          </div>
          <div className="info-row">
            <span className="info-label">令牌</span>
            <span className="info-value">{config.token_hint}</span>
          </div>
          <div className="info-row">
            <span className="info-label">指令注入</span>
            <span className="info-value">
              {config.instruct_enabled ? '✅ 启用' : '❌ 禁用'}
            </span>
          </div>
        </div>
        <div className="external-control-actions">
          <Button size="sm" onClick={testConnection}>测试连接</Button>
          {testResult && <span className="test-result">{testResult}</span>}
        </div>
      </section>

      {/* ── CLI 指引 ── */}
      <section className="external-control-section">
        <h3>CLI 工具下载</h3>
        <p className="cli-guide-text">
          外部 Agent 使用 <code>nuphus-cli</code> 控制 Nuphus 会话。
          下载地址：
          <a href="https://github.com/mrpulor-gh/nuphus/releases/latest" target="_blank">
            GitHub Releases
          </a>
        </p>
        <div className="external-control-actions">
          <Button size="sm" onClick={handleDownloadCli} disabled={downloading}>
            <IconDownload size={14} /> {downloading ? '打包中…' : '下载 CLI 源码包'}
          </Button>
          {downloadPath && (
            <span className="test-result">
              {downloadPath.startsWith('/') ? `已保存: ${downloadPath}` : downloadPath}
            </span>
          )}
        </div>
        <div className="cli-examples">
          <pre className="code-block">
{`# 注入指令
nuphus-cli instruct -m "帮我重构这个模块" --mode agent

# 门铃上报
nuphus-cli handoff -i "opencode::task-001" -s done -m "完成重构"

# 获取配置
nuphus-cli config`}
          </pre>
        </div>
      </section>

      {/* ── 安全提示 ── */}
      <section className="external-control-section">
        <h3><IconShield size={14} /> 安全说明</h3>
        <ul className="security-list">
          <li>令牌仅在 Nuphus 启动时生成，重启后轮换</li>
          <li>指令注入走与桌面端/手机端完全同一业务链路（submit_user_message）</li>
          <li>所有指令操作均记录审计日志</li>
          <li>绑定 0.0.0.0 时仅允许局域网访问，公网需自行配置防火墙</li>
        </ul>
      </section>
    </div>
  )
}
