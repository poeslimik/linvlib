# 서버 배포 치트시트

`.\tools\deploy-gui\start.bat`

배포 GUI는 처음 보는 서버 호스트 키를 저장하지 않습니다. `tools/deploy-gui/known_hosts`(또는 `config.json`의 `known_hosts`)에 운영 서버 공개키가 미리 있어야 ssh/scp가 동작합니다. 만드는 법은 [배포 GUI README](../tools/deploy-gui/README.md)를 보세요.

클라우드 VM에 linvlib를 올리고 재시작할 때 자주 쓰는 명령 모음입니다.  
아래 값은 **예시**이므로 본인 환경에 맞게 바꾸세요.


| 항목          | 값 (예시)                                           |
| ----------- | ------------------------------------------------ |
| 공인 IP / 호스트 | `129.225.165.107`                                |
| 도메인         | `https://linvlib.cloud`                          |
| SSH 사용자     | `ubuntu`                                         |
| SSH 키       | `C:\\Users\\iskim\\.ssh\\ssh-key-2026-07-28.key` |
| 서버 배포 경로    | `~/linvlib` (`/home/ubuntu/linvlib`)             |
| 앱 포트        | `3000` (nginx가 80/443 → 3000 프록시)                |


PowerShell에서는 매번 이렇게 두고 쓰면 편합니다.

```powershell
$KEY = "C:\\Users\\iskim\\.ssh\\ssh-key-2026-07-28.key"
$IP  = "129.225.165.107"
```

---

## 1. 리눅스 바이너리 빌드 (WSL Ubuntu)

Windows `.exe`가 아니라 **확장자 없는** `linvlib`을 올립니다. WSL에서 빌드하세요.

```bash
cd /mnt/c/Users/YOU/Documents/GitHub/linvlib   # 본인 클론 경로로
source "$HOME/.cargo/env"   # rustup 설치 직 필요할 때만
cargo build --release
ls -lh target/release/linvlib
file target/release/linvlib   # ELF 64-bit 이어야 함
```

산출물 경로 (Windows에서도 동일 파일):

`C:\Users\YOU\Documents\GitHub\linvlib\target\release\linvlib`

---



## 2. SSH 접속

```powershell
ssh -i $KEY ubuntu@${IP}
```

---



## 3. 파일 업로드 (PowerShell → 서버)



### 배포 폴더가 없을 때 (최초 1회)

서버(SSH)에서:

```bash
mkdir -p ~/linvlib/config
```



### 바이너리만 (Rust 로직 변경)

실행 중이면 덮어쓰기가 실패할 수 있으니, 막히면 먼저 중지:

```bash
# SSH
sudo systemctl stop linvlib
```

```powershell
scp -i $KEY target\release\linvlib ubuntu@${IP}:~/linvlib/
```

```bash
# SSH
chmod +x ~/linvlib/linvlib
sudo systemctl start linvlib
# 또는: sudo systemctl restart linvlib
```



### static만 (프론트 HTML/CSS/JS)

```powershell
scp -i $KEY -r static ubuntu@${IP}:~/linvlib/
```

서비스 재시작은 보통 필요 없습니다. 브라우저에서 **Ctrl+F5**로 캐시를 비우세요.

특정 파일만:

```powershell
scp -i $KEY static\js\pages\tierlist.js ubuntu@${IP}:~/linvlib/static/js/pages/
```



### 제목 규칙만

```powershell
scp -i $KEY config\title_rules.toml ubuntu@${IP}:~/linvlib/config/
```

```bash
# SSH — 규칙 파일은 기동 시 읽히므로 재시작
sudo systemctl restart linvlib
```



### 한 번에 (코드+프론트 배포)

```powershell
scp -i $KEY target\release\linvlib ubuntu@${IP}:~/linvlib/
scp -i $KEY -r static ubuntu@${IP}:~/linvlib/
scp -i $KEY config\title_rules.toml ubuntu@${IP}:~/linvlib/config/
```

```bash
# SSH
chmod +x ~/linvlib/linvlib
sudo systemctl restart linvlib
```



### `.env` 수정

비밀값이므로 Git에 올리지 마세요. 앱은 **기동 시** `.env`를 읽으므로, 바꾼 뒤에는 반드시 재시작합니다.

#### A) 서버에서 직접 수정 (권장)

```bash
# SSH
cd ~/linvlib
ls -la .env
nano .env          # 또는: vim .env
```

`nano` 사용법: 수정 → `Ctrl+O` Enter(저장) → `Ctrl+X`(종료)

```bash
sudo systemctl restart linvlib
sudo journalctl -u linvlib -n 30 --no-pager   # 기동 오류 확인
```

한 줄만 바꿀 때 예 (`EMAIL_DEV_MODE` 끄기):

```bash
cd ~/linvlib
grep EMAIL_DEV_MODE .env || echo 'EMAIL_DEV_MODE=false' >> .env
sed -i 's/^EMAIL_DEV_MODE=.*/EMAIL_DEV_MODE=false/' .env
grep EMAIL_DEV_MODE .env
sudo systemctl restart linvlib
```

`APP_BASE_URL`을 도메인으로 맞추기:

```bash
cd ~/linvlib
grep APP_BASE_URL .env || echo 'APP_BASE_URL=https://linvlib.cloud' >> .env
sed -i 's|^APP_BASE_URL=.*|APP_BASE_URL=https://linvlib.cloud|' .env
grep APP_BASE_URL .env
sudo systemctl restart linvlib
```



#### B) PC에서 고쳐 올린 뒤 덮어쓰기

로컬 `.env`를 서버용으로 맞춘 다음:

```powershell
scp -i $KEY .env ubuntu@${IP}:~/linvlib/.env
```

```bash
# SSH
sudo systemctl restart linvlib
```

로컬용(`APP_BASE_URL=http://localhost:3000`, `EMAIL_DEV_MODE=true` 등)을 그대로 올리면 **운영 동작이 깨질 수 있으니** 서버 값을 확인하세요.

#### 서버 `.env`에서 자주 보는 항목

```env
DATABASE_URL=sqlite:linvlib.db
JWT_SECRET=긴-임의-문자열
JWT_EXPIRY_HOURS=168
YES24_API_KEY=...
BIND_ADDR=0.0.0.0:3000
TRUSTED_PROXIES=
ADMIN_EMAIL=관리자@example.com
APP_BASE_URL=https://linvlib.cloud
EMAIL_DEV_MODE=false
SMTP_HOST=smtp.gmail.com
SMTP_PORT=587
SMTP_USERNAME=...
SMTP_PASSWORD=...
SMTP_FROM=linvlib <noreply@example.com>
RUST_LOG=info,linvlib=info
```

`YES24_API_KEY`는 필수. 카탈로그·신간은 [CATALOG.md](CATALOG.md).


| 변수               | 의미                                               |
| ---------------- | ------------------------------------------------ |
| `APP_BASE_URL`   | 인증 메일 링크의 공개 주소. 서버는 `https://linvlib.cloud`     |
| `EMAIL_DEV_MODE` | `true`이고 프로세스가 루프백에만 바인드된 경우에만 API에 인증 토큰. **운영은** `false`. 공개 바인드에서는 무시 |
| `ADMIN_EMAIL`    | 이 주소는 **메일 인증이 끝난 뒤에만** 관리자가 됩니다. 인증을 건너뛰지 않습니다 |
| `BIND_ADDR`      | 앱 리슨 주소. nginx만 붙이면 `127.0.0.1:3000`            |
| `TRUSTED_PROXIES` | 이 대역에서 온 연결만 전달 IP 헤더를 신뢰. 기본은 비어 있음(소켓 주소로 제한) |
| `SMTP_*`         | 인증 메일 발송. 운영에서는 설정할 것. 비어 있어도 API JSON에는 토큰을 넣지 않음 |


systemd 유닛에 `WorkingDirectory=/home/ubuntu/linvlib`가 있어야 `.env`를 그 경로에서 읽습니다. 기동이 이상하면 유닛을 확인하세요.

```bash
systemctl cat linvlib
```

---



## 4. 서비스 제어 (SSH)

```bash
cd ~/linvlib

sudo systemctl status linvlib --no-pager
sudo systemctl restart linvlib
sudo systemctl stop linvlib
sudo systemctl start linvlib

# 로그
sudo journalctl -u linvlib -n 80 --no-pager
sudo journalctl -u linvlib -f
```

systemd 유닛이 없다면:

```bash
cd ~/linvlib
pkill -f './linvlib' || true
nohup ./linvlib > linvlib.log 2>&1 &
```

nginx는 클라이언트 주소를 그대로 넘기지 말고 덮어씁니다. 그렇지 않으면 로그인 제한을 우회할 수 있습니다.

```nginx
proxy_set_header Host $host;
proxy_set_header X-Real-IP $remote_addr;
proxy_set_header X-Forwarded-For $remote_addr;
```

nginx (설정 바꾼 뒤에만):

```bash
sudo nginx -t
sudo systemctl reload nginx
sudo systemctl status nginx --no-pager
```

인증 속도 제한은 기본적으로 **소켓 주소**만 봅니다. `X-Real-IP` / `X-Forwarded-For`는 클라이언트가 임의로 넣을 수 있어서, nginx가 그 값을 그대로 넘기면 제한이 풀립니다. 사용자별 IP로 제한하려면 아래 두 줄을 같이 넣은 뒤에만 `TRUSTED_PROXIES`에 nginx 주소(같은 머신이면 `127.0.0.1/32,::1/128`)를 넣으세요. `X-Forwarded-For`가 있으면 그 맨 오른쪽 값을 쓰므로, 이 헤더만 클라이언트 값으로 남아 있으면 안 됩니다.

```nginx
proxy_set_header X-Real-IP $remote_addr;
proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
```

앱 포트를 바깥에 열지 않으려면 `BIND_ADDR=127.0.0.1:3000` 으로 두고 nginx만 붙입니다.

---



## 5. 동작 확인

```bash
# SSH — 앱 직접
curl -sI http://127.0.0.1:3000/health

# SSH — nginx 경유
curl -sI http://127.0.0.1/health
curl -sI https://linvlib.cloud/health
```

```powershell
# PC
curl.exe -sI https://linvlib.cloud/health
```

배포 후 프론트가 안 바뀌면 **Ctrl+F5**.

---



## 6. 업로드 실패 (`dest open … Failure`)

`scp: dest open "linvlib/linvlib": Failure` 가 나오면 서버 쪽 문제입니다.

```bash
# SSH
ls -la ~/linvlib
df -h ~
mkdir -p ~/linvlib/config
sudo chown -R ubuntu:ubuntu ~/linvlib
sudo systemctl stop linvlib   # 바이너리 잠김/권한 이슈 완화
```

그다음 PC에서 `scp`를 다시 실행하고 `systemctl start linvlib` 합니다.

---



## 7. 무엇을 올릴지 빠른 판단


| 변경 내용                     | 올릴 것             | 재시작                         |
| ------------------------- | ---------------- | --------------------------- |
| `src/**` (Rust)           | `linvlib` 바이너리   | `systemctl restart linvlib` |
| `static/**`               | `static/`        | 보통 불필요 (Ctrl+F5)            |
| `config/title_rules.toml` | 해당 파일            | 재시작                         |
| `.env`                    | `.env`           | 재시작                         |
| DB 스키마(마이그레이션)            | 바이너리 (마이그레이션 내장) | 재시작 — DB 파일은 백업 후 유지        |
| DB 파일 교체 | Deploy GUI의 로컬 `.db` 업로드 | 로컬 파일명과 관계없이 원격 백업 후 `linvlib.db`로 교체. 재시작 시 남은 마이그레이션이 적용됨 |


`migrations/`·소스·`target/` 전체는 서버에 올릴 필요 없습니다.

---



## 8. 신간 갱신 · DB 백업 · Discord

| 항목 | 값 |
| --- | --- |
| 신간 갱신 | 매일 **KST 23:30** · 예스24 (LN 카테고리 신상품 + 임프린트 최근 출간) |
| 갱신 대상 | 신간 목록에 뜨고 **이미 카탈로그에 있는** 작품만 (전량 검색 없음) |
| 미등록 신간 | 관리 UI **추천** 탭에 적재 → 관리자가 가져오기/숨기기 |
| 공급자 | 예스24 — [CATALOG.md](CATALOG.md) |
| DB 백업 | 매일 **KST 자정** 1회 |
| Discord 상태 | 스케줄 신간 갱신이 끝난 직후 (`DISCORD_STATUS_WEBHOOK_URL`) |
| 백업 보관 | **14일** (`BACKUP_RETAIN_DAYS`) |
| 백업 디렉터리 | `~/linvlib/backups` |

앱이 **실행 중에도** 백업할 수 있습니다 (SQLite 스냅샷).

선택 env:

```env
BACKUP_DIR=backups
BACKUP_RETAIN_DAYS=14
DISCORD_STATUS_WEBHOOK_URL=https://discord.com/api/webhooks/...
```

### 배포 후 502 / `VersionMismatch`

기동 로그에 `Error: VersionMismatch(N)` 이 보이면 **이미 적용된 migration N번 SQL이 바이너리와 다릅니다.**  
해결: 적용된 `migrations/0N…sql` 을 고치지 말고, 필요하면 DB `_sqlx_migrations` 체크섬을 맞추거나(운영 주의) 스키마 변경은 **새 migration 파일**로만 추가하세요. 자세한 배경은 [ARCHITECTURE.md](ARCHITECTURE.md#마이그레이션).
