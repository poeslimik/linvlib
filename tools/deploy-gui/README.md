# linvlib 로컬 배포 GUI

PC에서만 도는 작은 웹 UI입니다. 서버(linvlib)에 포함되지 않습니다.

## 준비

1. OpenSSH 클라이언트 (`ssh`, `scp`)와 WSL Ubuntu + Rust 툴체인
2. 설정 파일 만들기:

```powershell
cd tools\deploy-gui
copy config.example.json config.json
notepad config.json
```

`ssh_key`, `ssh_host`, `repo_dir` 등을 본인 환경에 맞게 수정합니다.  
`config.json`은 비밀 경로가 들어갈 수 있어 Git에 올리지 마세요.

### 서버 호스트 키 고정

`ssh`와 `scp`는 `StrictHostKeyChecking=yes`로 동작하고, `known_hosts`에 미리 넣어 둔 서버 키만 신뢰합니다. 처음 보는 키는 저장하지 않습니다. 파일이 없거나 그 안에 `ssh_host`와 같은 호스트의 키가 없으면 배포·원격 `.env`·DB 업로드는 실패합니다.

`known_hosts` 값은 `config.json`의 `known_hosts`입니다. 비어 있으면 `tools/deploy-gui/known_hosts`를 씁니다. 시스템 known_hosts는 보지 않습니다. 와일드카드와 `@cert-authority` 줄은 거부합니다.

키는 SSH가 아닌 경로로 확인합니다. 클라우드 웹 콘솔에서 서버에 접속한 뒤:

```bash
cat /etc/ssh/ssh_host_ed25519_key.pub
```

출력 앞에 `config.json`의 `ssh_host`와 똑같은 호스트를 붙여 `known_hosts`에 한 줄로 저장합니다.

```
YOUR_SERVER_IP ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI...
```

`ssh-keyscan`으로 받은 키는 그 네트워크의 공격자가 바꿔 칠 수 있으니 쓰지 마세요. `known_hosts`도 Git에 올리지 마세요.

이전 버전은 처음 본 서버 키를 그대로 저장했습니다. 그 상태로 신뢰할 수 없는 네트워크에서 이 GUI를 쓴 적이 있으면, 콘솔에서 다시 확인한 키로 파일을 만들고 `JWT_SECRET`, `ALADIN_TTB_KEY`, `SMTP_PASSWORD`를 바꾸세요.

## 실행

**가장 간단:** `tools\deploy-gui\start.bat` 을 더블클릭합니다.  
서버가 뜨고 브라우저가 http://127.0.0.1:8765 로 열립니다. (창을 닫으면 서버 종료)

또는:

```powershell
cd tools\deploy-gui
python server.py
```

## 기능

- **빌드&바이너리 / static / 제목 규칙** 체크 후 배포
- WSL `cargo build --release`
- `scp` 업로드, 바이너리 시 `systemctl stop` → 업로드 → `restart`
- SSH 테스트, 서비스 상태, journal 로그, 원격 즉시 백업
- **로컬 `.db` 업로드**: 파일명과 관계없이 서버 `linvlib.db`로 바꿔 교체. 원격 백업 → stop → 업로드 → WAL/SHM 정리 → 재시작
- **`.env` 편집**: 로컬/서버 `.env`를 메모장처럼 불러와 저장 (서버 저장 시 재시작 옵션). 내용은 로그에 남기지 않음

localhost에만 bind 됩니다. `Host`가 루프백이 아니거나 다른 사이트에서 온 API 요청은 거절합니다. 스테이징 파일은 `tools/deploy-gui/_uploads/`에 잠시 저장됩니다.
