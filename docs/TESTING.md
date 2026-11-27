# CopySync 실기기 테스트 가이드 (Server · Windows · Android)

이 문서는 **서버 1대 + Windows 데스크톱 + Android 폰**으로 실제 동기화를 검증하는
순서입니다. 모든 기기는 같은 LAN(또는 같은 서브넷)에 있어야 합니다.
(WireGuard 등 다른 서브넷이면 서버 주소를 IP로 직접 입력해야 합니다 — mDNS 검색은
링크-로컬이라 터널을 못 넘습니다.)

---

## 0. 설치 파일 받기

이 빌드 머신이 LAN에 파일을 서빙 중입니다:

> **http://192.168.20.177:8099/**

| 파일 | 용도 |
|---|---|
| `copysync-android.apk` | Android 앱 (디버그 서명, 사이드로드용) |
| `copysyncd-linux-amd64` / `-windows-amd64.exe` / `-macos-arm64` | 서버 (원하는 OS) |
| `copyctl-linux-amd64` / `-windows-amd64.exe` | CLI 클라이언트(선택, 추가 검증용) |
| `copysync-desktop-windows-x64.exe` | Windows 데스크톱 앱(빠른 테스트용, 빌드 완료 후 게시) |

**Windows 정식 설치파일(.msi/.exe)** 은 `v0.1.0` 태그 푸시로 GitHub Actions가 빌드 중입니다:
**github.com/maido-39/copysync → Actions → "desktop" 실행 → Artifacts → `copysync-windows`**
(WiX MSI + NSIS exe). 서명이 안 돼 SmartScreen 경고가 날 수 있습니다(→ 추가 정보 → 실행).

---

## 1. 서버 실행

서버는 LAN의 한 대(PC/노트북/리눅스 박스)에서 돌립니다. 둘 중 하나:

### 방법 A — Docker (권장)
```bash
git clone git@github.com:maido-39/copysync.git
cd copysync
docker compose up --build -d
```

### 방법 B — 바이너리 (Docker 없이)
리눅스/맥:
```bash
chmod +x copysyncd-linux-amd64
COPYSYNC_SERVER_NAME="home-server" \
COPYSYNC_DATA_DIR=./csdata \
COPYSYNC_HTTPS_ADDR=:8443 \
./copysyncd-linux-amd64
```
Windows(서버를 윈도우에서 돌릴 경우, PowerShell):
```powershell
$env:COPYSYNC_SERVER_NAME="home-server"; $env:COPYSYNC_DATA_DIR=".\csdata"; $env:COPYSYNC_HTTPS_ADDR=":8443"
.\copysyncd-windows-amd64.exe
```

- 기동 로그에 `spkiPin="..."` 와 `id=srv_...` 가 찍힙니다. **spkiPin** 을 메모해 두면
  페어링 때 핀을 직접 넣어 TOFU(최초접속 신뢰)를 건너뛸 수 있습니다.
- **방화벽**: 8443/TCP 인바운드를 허용하세요(Windows면 첫 실행 시 방화벽 팝업 → 허용).
- 서버 머신의 LAN IP 확인: 리눅스 `hostname -I`, Windows `ipconfig`. 이걸 `<SERVER_IP>`로 씁니다.

### 관리자 + OTP 발급
1. 브라우저로 **https://<SERVER_IP>:8443** 접속 → 자체서명 인증서 경고 수락.
2. 로그인 **admin / changeme** → 비밀번호 강제 변경.
3. **기기 페어링 → 페어링 코드 생성** → OTP(8자리) + QR이 뜸. QR에는 서버 주소·SPKI 핀·OTP가 들어있습니다.
4. (선택) **종단간 암호화(E2E)** 를 쓰려면, 모든 기기에서 **동일한 암호문(passphrase)** 을
   페어링 시 입력하세요. 서버는 내용을 못 봅니다(암호문만 중계).

---

## 2. Android 테스트

Android는 보안상 백그라운드 클립보드 읽기를 막으므로, 검증된 우회(권한 부여)가 한 번 필요합니다.

```bash
# 1) 설치 (USB 디버깅 ON + adb 연결, 또는 폰 브라우저로 위 URL의 apk 다운로드)
adb install -r copysync-android.apk

# 2) 백그라운드 캡처 권한 (ADB 또는 Shizuku로만 가능)
adb shell pm grant com.copysync.android android.permission.READ_LOGS
adb shell appops set com.copysync.android SYSTEM_ALERT_WINDOW allow

# 3) ★중요: 앱을 강제종료 후 다시 실행 (logcat 구독이 READ_LOGS를 상속해야 함)
adb shell am force-stop com.copysync.android
```
- adb가 없으면: 폰 브라우저로 `http://192.168.20.177:8099/copysync-android.apk` 받아 설치 →
  Shizuku로 같은 권한 2개 부여 → 앱 재실행.

### 페어링 + 사용
1. 앱 실행 → 하단 **페어링** 탭.
2. **같은 네트워크에서 서버 검색** 버튼으로 서버를 찾거나, **서버 주소**에
   `https://<SERVER_IP>:8443` 직접 입력.
3. **OTP** 입력, 기기 이름 지정, (E2E 쓰면) **암호문** 입력 → **페어링**.
4. **연결** 탭이 초록색 "● 연결됨" 이 되면 OK. 상태바에 포그라운드 알림이 떠 있어야 백그라운드 동기화가 동작합니다.

---

## 3. Windows 데스크톱 테스트

### 방법 A — 정식 설치파일(MSI/NSIS, 권장)
GitHub Actions(위 0번)에서 받은 `.msi` 실행 → 설치. WebView2는 Win10/11에 기본 포함.

### 방법 B — 단일 exe (빠른 테스트)
**`copysync-desktop-windows-x64.zip`** 다운로드 → 압축 풀기 → 같은 폴더의 exe 실행.
- zip 안에 `WebView2Loader.dll`이 함께 들어 있습니다. 이 빠른-테스트 exe는 gnu 크로스
  빌드라 로더 DLL이 정적 링크되지 않아 **exe 옆에 DLL이 있어야** 합니다(정식 MSI는 불필요).
- `WebView2Loader.dll이(가) 없어…` 오류가 났다면 → zip을 쓰거나, `WebView2Loader.dll`
  하나만 받아 exe와 같은 폴더에 두세요.
- 그 다음 WebView2 *런타임* 관련 오류가 나면 **Edge WebView2 Runtime(Evergreen)** 설치(Win10/11 보통 기본 포함).
- SmartScreen 경고(미서명) → **추가 정보 → 실행**.
- gnu 크로스빌드라 미묘한 문제가 있으면, 깔끔한 경로는 **CI의 .msi**(위 0번)입니다.

### 페어링 + 사용
앱의 **페어링** 탭에서 서버 주소 + OTP (+선택: 핀, E2E 암호문) 입력. 페어링 후 자동 연결.
창을 닫으면 **트레이로 최소화**되고 동기화는 계속됩니다(트레이 아이콘 우클릭 → 종료).
**설정** 탭에서 부팅 시 자동 시작을 켤 수 있습니다.

---

## 4. 테스트 매트릭스 (양방향으로 확인)

| 항목 | 방법 | 기대 결과 |
|---|---|---|
| 텍스트 | A기기에서 텍스트 복사 | B기기 클립보드에 즉시 반영 + 알림 |
| 리치텍스트/HTML | 브라우저/문서에서 서식 있는 텍스트 복사 | B기기에 붙여넣기 시 서식 유지 |
| 이미지 | 이미지 복사(또는 캡처) | B기기 클립보드에 이미지로 반영 (Windows: 그림판/Office엔 이미지, 탐색기엔 파일로 붙여넣기) |
| 파일 | 탐색기/파일관리자에서 파일 복사, Android 공유→CopySync | B기기 클립보드에 파일로 반영 → Ctrl+V/붙여넣기 |
| 여러 파일·폴더 | 파일 여러 개 또는 폴더 복사(Android: 여러 개 선택 후 공유) | B기기에서 한 번에 전부 붙여넣기, 폴더는 같은 구조로 |
| 파일(대용량) | 온디맨드 임계(기본 5 MiB) 초과 | 데스크톱: 자동 수신 후 클립보드. Android: 100 MB 이하·비데이터망이면 자동, 아니면 "받기" |
| 라우팅 | "전송 대상"에서 특정 기기만 선택 | 선택한 기기에만 전달 |
| 오프라인 큐 | B기기 끄고 A에서 복사 → B 켜기 | 재접속 시 최근 1시간 내 최신 20개만 조용히(알림 없이) 수신 — 관리자 설정 "오프라인 누적"에서 조절 |
| 자동 업데이트 | `scripts/release.sh X.Y.Z --publish ./data` | 데스크톱(에이전트+GUI, Tauri)이 6시간 내에 자동 설치·재시작 |
| Windows 설치/제거 | zip 압축 해제 → `CopySync\install.cmd` / `install.cmd uninstall` | `%LOCALAPPDATA%\Programs\CopySync`에 설치, 시작 메뉴·로그인 자동 시작 등록 / 제거 시 셋 다 삭제 |
| mDNS 검색 | 같은 LAN에서 "검색"/`copyctl discover` | 서버가 목록에 뜸 |
| E2E | 모든 기기 같은 암호문, 다른 기기엔 다른 암호문 | 같은 암호문끼리만 복호화; 서버 admin은 내용 못 봄 |

### (선택) CLI로 교차 검증
```bash
chmod +x copyctl-linux-amd64
./copyctl-linux-amd64 pair --server https://<SERVER_IP>:8443 --otp <OTP> --name laptop [--e2e-pass <암호문>]
./copyctl-linux-amd64 watch          # 들어오는 클립 출력/저장
./copyctl-linux-amd64 send --text "hello from cli"
./copyctl-linux-amd64 discover       # mDNS로 서버 찾기
```

### 자동 검증 (개발자용, 이 저장소에서)
```bash
# 서버 + copyctl: 단위/통합 테스트 (hub 라우팅·큐 peek/ack·ACL, 전송 계층, 프로토콜 벡터)
cd server && go vet ./... && go test -race ./...

# 데스크톱 core: 단위 테스트 + 프로토콜 벡터 (clients/desktop, conda env csdesk)
cargo test -p copysync-core

# Rust ↔ Go 실제 E2E 상호운용 (서버를 임시 포트에 띄워 텍스트/파일 왕복)
bash clients/desktop/verify_interop.sh

# 데스크톱 데몬(copysync-agent) 헤드리스 시나리오: 소켓 권한·단일 인스턴스·stale 소켓 회수·
# CLI 페어링·양방향 릴레이·서버 재시작 재접속·unauthorized 300s 백오프·SIGTERM 정리
cargo build --release -p copysync-agent && bash clients/desktop/verify_agent.sh

# Android: JVM 단위 테스트 (프로토콜 벡터 — E2E KDF/AEAD·privacy 분류·프레임 필드명 패리티)
cd clients/android && ./gradlew :app:testDebugUnitTest
```

`testdata/protocol-vectors.json`은 세 구현(Go/Rust/Kotlin)이 **같은 파일**로 검증하는
골든 벡터입니다. E2E 샘플(암호문)과 **청크 AEAD 벡터**(`e2e.chunked`: 고정 nonce prefix +
작은 청크로 멀티 청크/정확한 경계/빈 평문/기본 청크 4건 — 세 구현이 바이트 단위로 같은
암호문을 만들고, 절단·최종 청크 누락을 거부하는지 검증)는 Go에서 생성합니다 — 프로토콜을
바꾸면 `COPYSYNC_WRITE_VECTORS=1 go test ./cmd/copyctl -run TestProtocolVectors` 로 재생성한
뒤 나머지 두 테스트가 통과하는지 확인하세요.

---

### Windows 전용: RDP 클립보드 행 재현 테스트

```bash
# Windows 호스트에서 (Linux/macOS에서는 컴파일 체크만 됨)
cd clients/desktop && cargo test -p copysync-core --test win_hung_owner
```

지연 렌더 포맷을 등록한 뒤 메시지 펌프를 멈춘 클립보드 소유자(= 세션이 끊긴 rdpclip.exe)를
테스트가 직접 만들어, `read_blocked()`가 소유 프로세스명과 함께 감지하고 워커 스레드의 읽기가
실제로 블록되는지 확인합니다(약 10초).

Windows 호스트가 없으면 Linux에서 Wine으로 실행할 수 있습니다(크로스 빌드 → Wine 11 컨테이너,
Xvfb). Wine이 user32 클립보드·동기 `WM_RENDERFORMAT`·`IsHungAppWindow`를 구현하므로 감지
로직은 그대로 검증됩니다(2026-10-17 PASS, 7.3s):

```bash
bash clients/desktop/verify_win_hang.sh
```

RDP **세션 끊김** 분기(`WTSDisconnected` → `reads SUSPENDED: 세션 연결 끊김`)는 세션 상태를
시뮬레이션해 검증합니다: 단위 테스트 `engine::rdp_tests`(끊김 동안 읽기 0회·중단 보고 1회·복귀
시 재개 보고; 네이티브와 Wine의 Windows 빌드 모두 실행)와, 아무 PC에서나 돌려 볼 수 있는 필드
드라이런 — 환경 변수 `COPYSYNC_SIMULATE_RDP_DISCONNECT=1`로 에이전트/GUI를 띄우면 엔진이 즉시
`reads SUSPENDED`를 기록하고 클립보드를 건드리지 않아야 합니다. 실제 RDP 세션에서는
`COPYSYNC_DEBUG=1`로 실행 후 세션을 끊었다가 다시 붙어 `engine.log`의 `reads SUSPENDED` →
`reads RESUMED` 쌍을 확인하세요(2026-10-18 Windows 10 실기기에서 확인: 끊김 중 읽기 0회, 복귀 시 자동 재개).
주의: 세션 0(서비스·SSH 셸·비대화형 작업)은 WTS가 항상 Disconnected로 보고하므로 가드 대상에서 제외됩니다. 실제 RDP 세션 끊김 분기(`WTSDisconnected`)는 RDP
세션에서 `COPYSYNC_DEBUG=1`로 실행한 뒤 세션을 끊고 `engine.log`의 `reads SUSPENDED` 로그로
확인하세요.

## 5. 트러블슈팅

- **Android에서 내가 복사한 게 안 올라감** → READ_LOGS/오버레이 권한 부여 후 **앱 재실행** 했는지 확인(가장 흔한 원인).
- **연결이 안 됨** → 서버 8443 포트 방화벽, `<SERVER_IP>` 정확한지, 같은 서브넷인지 확인.
- **핀 불일치(MITM 경고)** → 서버 데이터 볼륨을 지우면 인증서/핀이 재생성됩니다. 그러면 모든 기기 재페어링 필요.
- **다른 서브넷/WireGuard** → mDNS 검색 대신 서버 IP를 직접 입력.
- **E2E인데 "복호화 불가"** → 기기들 암호문이 동일한지 확인.
- **서버가 E2E 필수인데 어떤 기기에서 보낸 게 아무 데도 안 감** → 그 기기에 E2E 패스프레이즈가 없음. 클라이언트가 "서버가 클립을 거부(E2E 필요)" 경고를 띄웁니다.
- **"인증 거부/다시 페어링" 안내** → 서버에서 기기가 삭제되었거나 토큰이 만료됨. Android는 동기화 서비스를 멈추고 배너를 띄우며, 데스크톱은 5분 간격으로만 재시도합니다. 페어링 해제 후 다시 페어링.
- **RDP 세션에서 가끔 복사가 안 넘어감** → 데스크톱에서 `COPYSYNC_DEBUG=1`로 실행하고 `logs/engine.log`에 `gen: retry`·`clipboard busy` 라인이 찍히는지 확인(클립보드 잠금 재시도가 동작 중이라는 뜻). 계속 실패하면 로그를 첨부해 보고.
