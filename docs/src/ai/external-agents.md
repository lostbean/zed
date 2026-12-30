---
title: External Agents - Zed
description: Install and use ACP-integrated External Agents such as Claude, Codex, OpenCode, Copilot, Cursor, and Pi Coding Agent in Zed.
---

# External Agents

External Agents are agents that integrate with Zed through the [Agent Client Protocol (ACP)](https://agentclientprotocol.com). Zed hosts the thread in the [Agent Panel](./agent-panel.md) and [Threads Sidebar](./parallel-agents.md#threads-sidebar), while the External Agent usually owns its own runtime, auth, model selection, tools, and native configuration.

Use [Terminal Threads](./terminal-threads.md) instead when you want to run a CLI or TUI directly in a terminal-backed thread.

External Agents run through their own process and provider relationship. Billing, legal terms, retention, and data handling are between you and the agent provider. Zed does not charge for External Agents.

For Zed-hosted models and Zed-managed AI features, see [AI Privacy](./privacy-and-security.md) and [Feedback and Training Data](./ai-improvement.md).

## Install from the ACP Registry {#registry}

The ACP Registry is the primary way to install common External Agents in Zed.

Open the registry with {#action zed::AcpRegistry}, or open [Agent Settings](./agent-settings.md) with {#action agent::OpenSettings}, go to the **External Agents** page, click `Add Agent`, and choose `Install from Registry`.

After installation, the agent appears in the new-thread menu in the Agent Panel and Threads Sidebar.

## Remove an External Agent {#remove-agent}

Open [Agent Settings](./agent-settings.md) with {#action agent::OpenSettings} and select **External Agents**. Click the trash icon beside the agent. Its tooltip is `Remove Registry Agent` or `Remove Custom Agent`, depending on how the agent was added.

This removes the agent's entry from `agent_servers` in your Zed settings. It does not uninstall the agent's own tools or sign you out of its provider. Downloaded packages can remain on disk after removal.

## Common Agents {#common-agents}

Common External Agents include:

- Claude
- Codex
- OpenCode
- Copilot
- Cursor
- Pi Coding Agent

This list is curated, not exhaustive. Open the ACP Registry in Zed for the current list of available agents.

For company-specific setup paths, including Claude, Codex, Gemini, OpenCode, Copilot, Cursor, Pi, and Poolside, see [AI by Company](./by-company.md).

## Claude Agent {#claude-agent}

Use Claude Agent when you want Claude running as an ACP-integrated External Agent in Zed.

Install Claude Agent from the [ACP Registry](#registry), then start a Claude Agent thread from the Agent Panel or Threads Sidebar. Claude Agent owns its own authentication and billing. An Anthropic API key configured for [Zed Agent](./zed-agent.md) does not automatically configure Claude Agent.

To choose your billing method, open a Claude Agent thread, run `/login`, and authenticate with an API key or with Claude Code where supported. Claude-specific files such as `CLAUDE.md` may be read by Claude Agent directly.

## Codex {#codex-cli}

Use Codex when you want Codex running as an ACP-integrated External Agent in Zed.

Install Codex from the [ACP Registry](#registry), then start a Codex thread from the Agent Panel or Threads Sidebar. Codex owns its own authentication and billing. An OpenAI API key configured for [Zed Agent](./zed-agent.md) does not automatically configure Codex.

Codex may support ChatGPT login, Codex API keys, OpenAI API keys, or Codex-native configuration depending on the installed version and environment. To change authentication, use the Codex thread's native login/logout flow.

## Gemini CLI {#gemini-cli}

Use Gemini CLI when you want Gemini running as an ACP-integrated External Agent in Zed.

Install Gemini CLI from the [ACP Registry](#registry), then start a Gemini CLI thread from the Agent Panel or Threads Sidebar. Gemini CLI owns its own authentication and may prompt you to log in with Google, Vertex AI, or another Gemini-supported flow.

If `GEMINI_API_KEY` or `GOOGLE_AI_API_KEY` is available to the agent process, Gemini CLI uses that key. Otherwise, if you have configured an API key for Zed's Google AI provider, Zed passes that key to Gemini CLI as `GEMINI_API_KEY`.

## OpenCode {#opencode}

Use OpenCode when you want OpenCode running as an ACP-integrated External Agent in Zed.

Install OpenCode from the [ACP Registry](#registry), then start an OpenCode thread from the Agent Panel or Threads Sidebar. OpenCode owns its own auth, model selection, and subscription behavior. To use OpenCode models in Zed Agent instead, configure [OpenCode API access](./use-api-access.md#opencode).

## Copilot {#copilot}

Use Copilot External Agents where available when you want Copilot running as an ACP-integrated External Agent in Zed.

Copilot agent auth is owned by the Copilot integration. To use Copilot Chat models in Zed Agent or Copilot for edit prediction, see [Use an Existing Subscription](./use-an-existing-subscription.md#github-copilot).

## Cursor {#cursor}

Use Cursor External Agents where available when you want Cursor running as an ACP-integrated External Agent in Zed.

Cursor subscriptions do not configure Zed's LLM provider settings. Use Cursor's external-agent or CLI/TUI setup where available.

## Pi Coding Agent {#pi}

Use Pi Coding Agent when you want Pi running as an ACP-integrated External Agent in Zed.

Pi is an agent harness, not a Zed LLM subscription. Configure any provider auth, subscriptions, tools, or model choices in Pi.

## Poolside {#poolside}

Use Poolside when you want Poolside running as an ACP-integrated External Agent in Zed.

Install Poolside from the [ACP Registry](#registry), then start a Poolside thread from the Agent Panel or Threads Sidebar. If you haven't authenticated yet, the thread offers `Log in to Poolside`, which runs `pool login` in a terminal. Authentication and model selection are configured through Poolside, not Zed.

To configure Poolside from the terminal instead, install the [Poolside Agent CLI](https://github.com/poolsideai/pool), then run:

```sh
pool acp setup --editor zed
```

This command always writes to `~/.config/zed/settings.json`, which is Zed's settings file on macOS and on Linux without a custom `XDG_CONFIG_HOME`. On Windows, or with a custom config directory, install from the registry or use the manual configuration below instead. You do not need to restart Zed. It detects the settings change automatically. Select `Poolside` from the new-thread menu.

To configure it manually, install the [Poolside Agent CLI](https://github.com/poolsideai/pool), make sure `pool` is on your `PATH`, then add it as a [Custom Agent](#custom-agents):

```json [settings]
{
  "agent_servers": {
    "Poolside": {
      "command": "pool",
      "args": ["acp"],
      "type": "custom"
    }
  }
}
```

See [Poolside's Zed documentation](https://docs.poolside.ai/tools/zed) for more setup details.

## Start an External Agent Thread {#start-thread}

Open the [Agent Panel](./agent-panel.md), then use the agent selector or the new-thread menu to start a thread with an installed External Agent.

If an agent reports the limits of your subscription, the new-thread menu shows how much of the weekly limit is left and when it resets next to the agent's name. If the agent can't be used, the menu shows why. To see every limit, open the [Agent Usage tab](#agent-pools) and hover over the agent. Opening the menu reads limits that are more than five minutes old, which can start agents that aren't running yet. No prompt is sent.

Zed saves the last reading of each week in its local database, together with the email address and organization of the account if the agent reports them.

You can also create keybindings for specific agents with {#action agent::NewExternalAgentThread}.

### Choose an Agent for a Project {#project-default}

When you open a new thread in a project that has no default yet, Zed asks which agent new threads there should use. Choose an agent or an [agent pool](#agent-pools), then click `Save`. You can also ignore the question and start typing.

After that, every new thread in the project starts from your choice. Choosing another agent in the new-thread menu applies to that one thread only. To change the default, choose `Change Project Default…` in the new-thread menu. In the `+` menu of a project in the Threads Sidebar, it is below the list of agents.

All Git worktrees of a repository share one default. Zed saves your choices in the [`project_agents`](../reference/all-settings.md#project-agents) setting. If the agent or pool is removed later, Zed asks again.

## Agent Pools {#agent-pools}

If you have several subscriptions of one provider, you can put them in a pool. Start a thread from the pool, and Zed picks the account for it.

First add one agent per account, for example two Claude agents that each use their own configuration folder, and sign in to each. Then open [Agent Settings](./agent-settings.md), go to the **External Agents** page, click `Add Agent`, and choose `Add Agent Pool`. Give the pool a name and check its agents. A pool should hold accounts of one provider, but Zed doesn't check this. Check your provider's terms before you share work between several accounts.

The pool appears in the new-thread menu with the account that it would use next. If some of its accounts can't be used, it also shows how many can. The `+` button of a project in the [Threads Sidebar](./parallel-agents.md#running-multiple-threads) lists all accounts of the pool that a new thread will use, in the order in which Zed would use them.

Zed picks the account like this:

- It skips accounts that are at a limit, need a sign-in, or didn't start.
- Among the others, it picks the one with the most weekly allowance left per day until its reset. Allowance that is about to expire is used first.
- Each thread that is running on an account lowers that account's rank, so that threads started together are spread out.
- An account whose usage isn't known comes after those with known usage.

To see this order, choose `View Usage` in the new-thread menu, or run {#action agent::ViewUsage}. The tab lists the accounts of each pool, the next one first, with:

- **Left This Week** and **Resets**: how much of the weekly limit is left, and until when. For an account that can't be used, **Left This Week** shows why, and **Resets** shows when a limit ends. Click `Sign In` to open a thread on the account and sign in there.
- **Running**: the threads that are working on the account in Zed.
- **Pace**: the account's use compared with using the week evenly. `46% behind` means that 46% of the week's allowance would be left at the reset if you used an even share each day from now on.
- **Priority**: the number that Zed compares. It is the percentage left per day until the reset, divided by the running threads plus one.

The tab also shows the agents that are in no pool, and which accounts the latest threads from pools got and why. Hover over an account to see all of its limits. The numbers update while the agents work. To read them again from every agent, click `Read Again`. To change a pool, click `Edit Pool`.

Below the accounts, the tab warns you when an account didn't start, when its numbers are old because the last read failed, and when two accounts of a pool use the same login and so share one allowance. An agent that the pool names but the project doesn't have is listed as `Not found`.

A thread keeps its account once you have sent the first message. If the account reaches its limit before that, Zed moves your draft to another account when you send it. If every account is at its limit, nothing is sent, and Zed shows when the first one can be used again. After the first message, the limit error has a button that starts a new thread from the pool.

If the account of a new thread needs a sign-in or doesn't start, Zed moves the thread to the next account, with what you wrote. If no account can be used, Zed shows the reason for each one.

Zed picks such an account again after 10 minutes, or as soon as you sign in, start a thread on it, or click `Read Again`. After a limit error, it waits until the reset time if the agent names one.

When a thread from a pool [creates another thread](#thread-tools), Zed picks an account from the same pool for it, unless the agent names a different agent or pool.

Pools are saved in the [`agent_pools`](../reference/all-settings.md#agent-pools) setting.

## Configuration Boundaries {#configuration-boundaries}

External Agents run as separate processes that communicate with Zed over ACP. This creates a boundary between Zed configuration and agent-native configuration.

| Capability                                | Behavior in External Agent threads                                                         |
| ----------------------------------------- | ------------------------------------------------------------------------------------------ |
| Model/provider config                     | Usually owned by the External Agent                                                        |
| Auth/API keys/subscriptions               | Usually owned by the External Agent                                                        |
| [Zed Agent profiles](./agent-profiles.md) | Do not apply unless the integration says otherwise                                         |
| Zed Skills                                | Do not apply as Zed Skills                                                                 |
| Native agent skills/instructions          | Depends on the agent                                                                       |
| Zed MCP servers                           | May be forwarded over ACP                                                                  |
| Native MCP config                         | May also be read by the agent                                                              |
| Tool permissions                          | Zed ACP/tool forwarding permissions may apply; native tool permissions depend on the agent |

For Zed's native agent configuration, see [Zed Agent](./zed-agent.md).

## Agent-Specific Auth and Config {#agent-auth-config}

When an agent offers model selection, mode, thinking effort, or a Fast Mode toggle, those controls appear in the message composer. Open **Agent Options** for the agent's other settings.

External Agents may have their own sign-in flow, API key setup, subscription behavior, environment variables, and config files.

Examples:

- Claude Agent may use Claude Code auth and Claude-native config.
- Codex may use ChatGPT login, Codex API keys, OpenAI API keys, or Codex-native config.
- Cursor subscriptions do not configure Zed's LLM provider settings; use Cursor's agent or CLI setup where available.
- Pi Coding Agent is an agent harness. Configure provider auth in Pi.

If an External Agent supports subscription-backed behavior, configure that in the agent unless the agent's Zed integration says otherwise.

## Remote Projects {#remote-projects}

External Agents may read credentials locally, remotely, or through their own sign-in flow. Check the specific agent's setup path when using SSH, dev containers, or other remote projects.

Zed LLM provider API keys saved in the local keychain are not automatically the same as an External Agent's credentials.

## Custom Agents {#custom-agents}

Use custom agents when you are developing an ACP-compatible agent or need to run an agent that is not in the registry.

Open [Agent Settings](./agent-settings.md), go to the **External Agents** page, click `Add Agent`, and choose `Add Custom Agent`. Zed opens your settings file with an `agent_servers` entry.

```json [settings]
{
  "agent_servers": {
    "my-agent": {
      "type": "custom",
      "command": "node",
      "args": ["~/projects/agent/index.js", "--acp"],
      "env": {}
    }
  }
}
```

Registry-installed agents can also have per-agent settings under `agent_servers.<agent-id>`.

### Protocol Version {#protocol-version}

Zed talks to external agents over version 1 of the Agent Client Protocol. Version 2 is in beta. With it, agents can report all work that goes on after they respond, such as dev servers and background commands, and Zed shows how many of these tasks are running. To choose the version for an agent, set `protocol`:

```json [settings]
{
  "agent_servers": {
    "claude-acp": {
      "type": "registry",
      "protocol": "auto"
    }
  }
}
```

- `"auto"` uses version 2, or version 1 if the agent doesn't support version 2.
- `"v1"` always uses version 1.
- `"v2"` always uses version 2. The agent fails to start if it doesn't support it.

A change applies the next time Zed starts the agent.

## Extension-Provided Agents {#extension-agents}

Extension-provided agents are deprecated. The [ACP Registry](#registry) is now the way to install agents, and previously installed extension agents are automatically migrated to their registry equivalents.

For details, see [Agent Server Extensions](../extensions/agent-servers.md).

## Importing Threads {#importing-threads}

Zed can import existing threads from configured External Agents so they appear in your [Thread History](./agent-panel.md#multiple-threads) alongside the rest of your threads.

Open the Threads Sidebar with {#kb multi_workspace::ToggleWorkspaceSidebar}, then open Thread History by clicking the clock icon at the bottom of the sidebar or running {#action agents_sidebar::ToggleThreadHistory} from the Command Palette. Click **Import Threads**, choose the agents you want to import from, then click **Import Threads** again.

Zed connects to each selected agent over ACP and adds sessions that are not already in your history. Imported threads are archived entries; open one to restore it and continue where you left off.

Only configured External Agents appear in the import dialog. Sessions without an associated working directory are skipped, and re-importing is safe because threads already in your history are skipped.

## MCP {#mcp}

Zed-configured [MCP servers](./mcp.md) may be forwarded to External Agents over ACP. External Agents may also read their own native MCP configuration.

If an MCP tool does not appear in an External Agent, check both Zed's MCP server configuration and the agent's native MCP configuration.

## Working with Other Threads {#thread-tools}

External agents can start other agent threads and work with them, using the same [thread tools](./tools.md) as the Zed Agent. This is off by default. To turn it on, add this to your settings:

```json [settings]
{
  "agent": {
    "external_agent_thread_tools": true
  }
}
```

Zed then gives external agents an MCP server called `zed-threads` in every local project. It applies to threads you open after changing the setting.

Zed asks before an external agent creates, messages, or stops a thread. To change that, use [tool permissions](./tool-permissions.md) for `create_thread`, `send_message_to_thread`, or `cancel_thread`. Always allowing `create_thread` in one thread doesn't cover other projects, so Zed keeps asking about those unless your settings allow the tool. The agent may also ask, following its own permission settings.

With this setting on, you can also [reference any thread](./agent-panel.md#referencing-threads) in a message to an external agent.

## Controlling Threads from Another Device {#remote-access}

Zed can serve a small page for controlling agent threads from a phone or another computer. You can start, read, message, stop, and archive threads there, and answer their permission requests and questions. It is off by default. To turn it on, add this to your settings:

```json [settings]
{
  "agent": {
    "remote_access": true
  }
}
```

Zed only listens on your computer, at port 7842. To reach it from another device, install [Tailscale](https://tailscale.com) on both, then run this on your computer:

```sh
tailscale serve --bg 7842
```

Open the `https://` address it prints on the other device, then run {#action agent::CopyRemoteAccessCode} from the Command Palette and paste the code into the page. Anyone with the code and access to your Tailscale network can message your agents and approve what they ask for, so keep it private.

Thinking and the details of tool calls, such as edits and command output, load when you open them. Your computer draws Mermaid diagrams for the page. Images that an agent links to are shown when they are in the project.

The plus button starts a thread with the agent or [agent pool](#agent-pools) you choose, in a project that is open in Zed, a recent one, or any other folder on your computer. While an agent works, your next messages wait below the conversation, where you can edit or delete them until the agent receives them.

Threads that an agent created, and side chats, are listed below the thread they came from. While you read a thread, the bar at the top opens its sub-threads, or the thread it came from.

Tap the name of a thread to see how full its context window is, what it cost, the agent's plan, and its pull requests. You can also change the model, thinking, effort, and other settings that the agent offers. A change only applies to that thread, unless the agent itself remembers it.

In a wide window, the threads stay beside the conversation, and the details too when there is room. Press `j` or `k` for the next or previous thread, `n` for a new one, `/` to write a message, `Esc` to leave the message box, and `d` to show or hide the details. With a physical keyboard, `Enter` sends and `Shift-Enter` starts a new line.

Your computer has to be awake with Zed running. When you open a thread or start one in a project that is closed, Zed opens the project beside the others, without changing what your computer shows. A folder that you never opened before starts in [Restricted Mode](../worktree-trust.md) until you trust it on your computer. Projects on [remote servers](../remote-development.md) have to be opened on your computer first.

To archive a thread, open its details and choose **Archive thread**, or **Archive with sub-threads** to include the threads created from it. With a mouse, you can also point at a thread in the list and click its archive button. This works like [archiving in Zed](./parallel-agents.md): a running thread has to stop first, and a Git worktree that Zed created is saved and removed once no other thread uses it. Restore archived threads in Zed.

To comment on part of a thread, select the text and choose **Quote**. It is added to the message box as a quote, and you can write or record your comment below it. You can add several quotes, each with its own comment, before you send the message.

The microphone button records a message, and moving bars show that it hears you. The recording is saved on the device while you speak, and your computer turns it into text with the provider you use for [dictation](./agent-panel.md). The text lands in the message box, so you can check it before sending.

You can also attach photos and files, up to 32 MB each. On a computer, paste them or drop them onto the page. Photos are scaled down before they are sent. Agents that don't accept images get a link to the file, which Zed saves in your computer's temporary folder.

The bell button turns on notifications for the device you are using. It then hears when a thread finishes, needs you, or stops because of a problem, even while the page is closed. On an iPhone or iPad, first choose **Share > Add to Home Screen** and open the page from there, where it asks for the access code again. A notification shows the title of the thread and what happened, but none of its messages. It is encrypted and travels through the push service of the browser, such as Apple's or Google's, so it also arrives without a connection to your computer. Opening the thread needs that connection. A device gets no notification about a thread that it is showing.

Without a connection, the page still shows the threads you opened recently, which it keeps on the device. Messages you send wait there and go out once the page is open and connected again. Answers to permission requests never wait: they need a connection.

## Debugging {#debugging-agents}

Use {#action dev::OpenAcpLogs} from the Command Palette to inspect messages between Zed and an External Agent.

Include ACP logs when reporting issues with External Agents.
