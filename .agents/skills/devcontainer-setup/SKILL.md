---
name: devcontainer-setup
description: 'Set up VS Code dev containers for projects with parent folder access. Use when asked to "set up a dev container", "create a devcontainer", "add dev container support", "configure a development container", or when the user wants Docker-based development environments. Supports creating devcontainers from scratch using base OS images (Debian, Ubuntu, etc.), copying patterns from existing sibling projects (e.g. RTK OS pattern), or customizing Dockerfiles with specific development libraries. Always mounts the parent workspace folder so sibling projects are accessible.'
---

# Dev Container Setup

Create and configure VS Code dev container environments for projects. The generated configuration always mounts the **parent folder** of the workspace so that sibling project folders are accessible from within the container (e.g. `ls ..` shows other projects).

## When to Use This Skill

* User asks to "set up a dev container", "create a devcontainer", "add devcontainer support"
* User wants to create a Docker-based development environment for a project
* User wants to base a dev container on an existing sibling project's pattern
* User wants a specific OS (Debian, Ubuntu, etc.) with particular development libraries

## Prerequisites

* Docker must be installed on the host machine
* The VS Code "Dev Containers" extension (`ms-vscode-remote.remote-containers`) must be installed
* The project must be located in a folder under `~/workspace/` (or the user must specify the parent folder path)

## Key Concepts

### Parent Folder Mounting (CRITICAL)

The most important convention is that the **entire parent folder** (typically `~/workspace`) is bind-mounted into the container — not just the project folder. This means:

* From a terminal inside the container, `ls ..` shows all sibling project folders
* Cross-project references and builds work naturally
* The `workspaceFolder` directive then points VS Code at the specific project subfolder

This is achieved with two devcontainer.json properties working together:

```jsonc
// Mount the parent folder (e.g. ~/workspace) into the container
"workspaceMount": "source=${localEnv:HOME}/workspace,target=/home/<REMOTE_USER>/workspace,type=bind",
// Point VS Code at this specific project within the mounted parent
"workspaceFolder": "/home/<REMOTE_USER>/workspace/${localWorkspaceFolderBasename}",
```

Replace `<REMOTE_USER>` with the container's non-root user (e.g. `vscode`, `rtkuser`, `dev`).

If the user's projects are NOT under `~/workspace`, ask them for the parent folder path and adjust accordingly. The `source=` side uses `${localEnv:HOME}` to reference the host home directory; adjust the relative path to match the actual parent folder location.

### Two Structural Variants

#### Variant A: Pre-built Image (flat file)

For projects using a pre-built Docker image (e.g. from a registry), use a single `.devcontainer.json` file at the project root:

```
project/
└── .devcontainer.json
```

Use the `"image"` property to reference the image.

#### Variant B: Custom Dockerfile (folder)

For projects that need a custom image built from a Dockerfile, use a `.devcontainer/` folder:

```
project/
└── .devcontainer/
    ├── devcontainer.json
    └── Dockerfile
```

Use the `"build"` property with `"dockerfile": "Dockerfile"` in devcontainer.json.

## Step-by-Step Workflow

### Step 1: Determine the Configuration Source

Ask the user (or infer from their request) which approach to use:

1. **Copy from existing project**: User says something like "use the RTK OS pattern from ../applied-mathematics-library" — read the referenced project's devcontainer config and adapt it.
2. **Base OS image**: User says something like "Debian 13 minimal" or "Ubuntu 24.04" — use a Microsoft dev container base image or official Docker image.
3. **Custom requirements**: User specifies libraries, tools, or language runtimes they need.

### Step 2: Determine the Remote User

* For RTK OS-based images, the remote user is typically `rtkuser`
* For Microsoft dev container images, the remote user is typically `vscode`
* For custom images, the user should specify, or default to `vscode`
* The remote user must exist in the image (or be created in the Dockerfile)

### Step 3: Determine the Parent Folder

* Default assumption: the project is under `~/workspace/`
* Verify by checking the actual path of the current workspace
* If the project path is e.g. `/home/user/workspace/my-project`, then the parent mount source is `${localEnv:HOME}/workspace`
* If the project is elsewhere, adjust the `workspaceMount` source path accordingly
* The target path should mirror the source structure: `/home/<REMOTE_USER>/workspace`

### Step 4: Generate the devcontainer.json

Use the appropriate template below based on the variant chosen. Always include:

1. **`workspaceMount`** — mounts the parent folder
2. **`workspaceFolder`** — points to the project subfolder using `${localWorkspaceFolderBasename}`
3. **`shutdownAction": "none"`** — keeps the container alive when VS Code disconnects
4. **`remoteUser`** — the non-root user to use inside the container

### Step 5: Generate the Dockerfile (if Variant B)

If using a custom Dockerfile, create it based on the user's OS/library requirements.

### Step 6: Validate the Setup

After creating the files, verify:
* The devcontainer.json is valid JSON (with comments allowed — JSONC format)
* The Dockerfile builds (if applicable)
* The `workspaceMount` source path exists on the host
* The `remoteUser` exists in the container image

## Templates

### Template: Pre-built Image (Variant A)

`.devcontainer.json` at project root:

```jsonc
// Dev container for <PROJECT_NAME>
{
    "name": "<CONTAINER_DISPLAY_NAME>",
    "image": "<DOCKER_IMAGE>",
    "runArgs": [
        "--name=vsc-<PROJECT_KEBAB_NAME>"
    ],
    "shutdownAction": "none",
    "remoteUser": "<REMOTE_USER>",
    "workspaceMount": "source=${localEnv:HOME}/workspace,target=/home/<REMOTE_USER>/workspace,type=bind",
    "workspaceFolder": "/home/<REMOTE_USER>/workspace/${localWorkspaceFolderBasename}",
    "mounts": [
        "source=/var/run/docker.sock,target=/var/run/docker.sock,type=bind"
    ],
    "customizations": {
        "vscode": {
            "extensions": [
                // Add extensions appropriate to the project
            ],
            "settings": {
                "files.insertFinalNewline": true,
                "files.trimFinalNewlines": true,
                "files.trimTrailingWhitespace": true,
                "terminal.integrated.detectLocale": "off",
                "terminal.integrated.showExitAlert": false,
                "terminal.integrated.enablePersistentSessions": false,
                "terminal.integrated.persistentSessionScrollback": 10000,
                "terminal.integrated.scrollback": 10000
            }
        }
    }
}
```

### Template: Custom Dockerfile (Variant B)

`.devcontainer/devcontainer.json`:

```jsonc
// Dev container for <PROJECT_NAME>
{
    "name": "<CONTAINER_DISPLAY_NAME>",
    "build": {
        "dockerfile": "Dockerfile"
    },
    "runArgs": [
        "--name=vsc-<PROJECT_KEBAB_NAME>"
    ],
    "shutdownAction": "none",
    "remoteUser": "<REMOTE_USER>",
    "workspaceMount": "source=${localEnv:HOME}/workspace,target=/home/<REMOTE_USER>/workspace,type=bind",
    "workspaceFolder": "/home/<REMOTE_USER>/workspace/${localWorkspaceFolderBasename}",
    "mounts": [
        "source=/var/run/docker.sock,target=/var/run/docker.sock,type=bind"
    ],
    "customizations": {
        "vscode": {
            "extensions": [
                // Add extensions appropriate to the project
            ],
            "settings": {
                "files.insertFinalNewline": true,
                "files.trimFinalNewlines": true,
                "files.trimTrailingWhitespace": true,
                "terminal.integrated.detectLocale": "off",
                "terminal.integrated.showExitAlert": false,
                "terminal.integrated.enablePersistentSessions": false,
                "terminal.integrated.persistentSessionScrollback": 10000,
                "terminal.integrated.scrollback": 10000
            }
        }
    }
}
```

`.devcontainer/Dockerfile`:

```dockerfile
FROM <BASE_IMAGE>

# Install development dependencies
RUN apt-get update && export DEBIAN_FRONTEND=noninteractive \
    && apt-get install -y --no-install-recommends \
    <PACKAGES> \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

# Create non-root user if not already present in base image
ARG USERNAME=vscode
ARG USER_UID=1000
ARG USER_GID=$USER_UID
RUN if ! id -u $USERNAME >/dev/null 2>&1; then \
    groupadd --gid $USER_GID $USERNAME \
    && useradd --uid $USER_UID --gid $USER_GID -m -s /bin/bash $USERNAME \
    && apt-get update && apt-get install -y sudo \
    && echo "$USERNAME ALL=(ALL) NOPASSWD:ALL" >> /etc/sudoers.d/$USERNAME \
    && chmod 0440 /etc/sudoers.d/$USERNAME; \
    fi
```

## Common runArgs Options

Include these based on the project's needs — do NOT include them by default unless the user asks or the base pattern includes them:

| Argument | Purpose | When to include |
|----------|---------|-----------------|
| `--net=host` | Share host network interfaces | DDS, network services, or when port forwarding is insufficient |
| `--privileged` | Full host device access | Hardware access, embedded OS builds (e.g. ELBE) |
| `--cap-add=SYS_PTRACE` + `seccomp=unconfined` | Allow ptrace-based debugging | C/C++ debugging with GDB |
| `--env=DISPLAY` + X11 volume mounts | GUI application support | GUI apps, Qt, GTK applications |
| `--volume=/dev/dri:/dev/dri:rw` | GPU/graphics acceleration | 3D rendering, GPU compute |

## Common Extension Sets

Choose extensions based on the project's language/framework:

### C/C++ Development
```json
"ms-vscode.cpptools",
"twxs.cmake",
"ms-vscode.cmake-tools"
```

### Python Development
```json
"ms-python.python",
"ms-python.vscode-pylance"
```

### Go Development
```json
"golang.go"
```

### Web/Node.js Development
```json
"dbaeumer.vscode-eslint",
"esbenp.prettier-vscode"
```

### General/Common
```json
"streetsidesoftware.code-spell-checker",
"bierner.markdown-preview-github-styles",
"bierner.markdown-mermaid",
"davidanson.vscode-markdownlint",
"ms-azuretools.vscode-docker",
"GitHub.copilot",
"GitHub.copilot-chat"
```

## Copying an Existing Pattern

When the user asks to base the config on an existing project:

1. Read the referenced project's `.devcontainer.json` or `.devcontainer/devcontainer.json`
2. Read the Dockerfile if one exists
3. Adapt the config:
   * Change the `"name"` to reflect the current project
   * Change the `--name=` in runArgs to use the current project's kebab-case name
   * Keep the `workspaceMount` and `workspaceFolder` pattern (these are universal)
   * Keep the `remoteUser` to match the base image
   * Adjust extensions and settings as needed for the current project
   * Adjust `triggerTaskOnSave` tasks or remove them if not applicable
4. If a Dockerfile is involved, adapt it for the current project's needs

## Troubleshooting

| Issue | Solution |
|-------|----------|
| `ls ..` only shows current project | Check `workspaceMount` — it must mount the parent folder, not just the project |
| Permission denied on files | Ensure `remoteUser` matches the UID/GID that owns the mounted files |
| Container name conflict | Change `--name=` in runArgs to a unique name |
| Extensions not installing | Verify extension IDs are correct and available in the VS Code Marketplace |
| Cannot run Docker inside container | Ensure docker.sock mount is present in `mounts` |
| GUI apps don't display | Add `--env=DISPLAY`, `--volume=/tmp/.X11-unix:/tmp/.X11-unix:rw` to runArgs, and run `xhost +local:` on host |
| TLS / x509 certificate error pulling images | See **Corporate Proxy / TLS Errors** section below |

### Corporate Proxy / TLS Errors

**Symptom**: `docker pull` or `docker buildx build` fails with:
```
tls: failed to verify certificate: x509: certificate signed by unknown authority
```

**Root cause**: A corporate SSL-inspection proxy (e.g. Netskope, Zscaler, Palo Alto) intercepts TLS connections and re-signs them with its own CA certificate. Docker must trust this CA.

**Diagnosis steps**:

1. Confirm the proxy is intercepting by checking the issuer of the Docker Hub certificate:
   ```bash
   openssl s_client -connect registry-1.docker.io:443 -servername registry-1.docker.io </dev/null 2>&1 | grep issuer
   ```
   If the issuer mentions a proxy vendor (Netskope, Zscaler, etc.) instead of DigiCert/Amazon, SSL inspection is active.

2. Check if the corporate CA is installed on the host:
   ```bash
   ls /usr/local/share/ca-certificates/
   ```

3. Check if the CA bundle is up to date:
   ```bash
   stat -c '%Y %n' /etc/ssl/certs/ca-certificates.crt
   ```

4. Check when Docker was started:
   ```bash
   systemctl show docker --property=ActiveEnterTimestamp
   ```

5. **If the CA bundle was updated AFTER Docker started**, Docker is still using the old bundle. The fix is simply:
   ```bash
   sudo systemctl restart docker
   ```

**If the corporate CA is not installed at all**:

1. Obtain the corporate root CA certificate (PEM format, `.crt` extension)
2. Install it:
   ```bash
   sudo cp corporate-ca.crt /usr/local/share/ca-certificates/
   sudo update-ca-certificates
   sudo systemctl restart docker
   ```

**Key insight**: Docker reads the system CA certificate bundle at daemon startup and does NOT reload it dynamically. Any time CA certificates are added or updated on the host, Docker must be restarted with `sudo systemctl restart docker`.
