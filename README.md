# SPECTRA — AI 사용량 위젯

> 포커스 도크 디자인을 사용하는 React/TypeScript + Tauri 프로젝트입니다. 이전 세 시안과 `app.js`는 시각 회귀 기준선으로 보존합니다.

Claude·OpenAI Codex·Antigravity의 **개인 요금제 잔여량**을 확인합니다. Windows 트레이·작업표시줄에 이어 macOS 메뉴 막대용 구현과 빌드 경로를 추가했습니다. Mac 설치파일과 검증 범위는 [macOS 안내](./docs/macos.md)를 확인하세요. iOS는 후속 플랫폼입니다.

## 현재 구현

- Windows 미니 창·대시보드·트레이 숨김/복원·단일 실행
- macOS 메뉴 막대와 공통 포커스 도크·미니 창, 다크/라이트 모드
- Codex 공식 App Server의 ChatGPT 계정 및 rate limit 조회
- Claude 공식 로그인 상태와 사용자가 동의해 설치하는 status line 한도 브리지
- 브라우저에서는 디자인 확인용 예시 수치, 네이티브 앱에서는 실제 값이 없을 때 `—` 표시
- provider 토큰·이메일·세션 원문을 React 또는 SPECTRA 사용량 캐시에 복제하지 않음

## 확정된 방향

데스크톱 A와 모바일 C를 합친 구성을 제품 기준으로 확정했습니다. Figma가 아니라 [코드 퍼스트 디자인 기준선](./docs/design-baseline/README.md)과 검증된 스크린샷이 디자인 원본입니다. B와 화면 아래 시안 전환 막대는 비교 실험으로만 보존합니다.

## 실행

```powershell
npm run dev
```

제품 빌드와 메모리 경로 검증:

```powershell
npm run build
npm run verify:memory
```

Windows Tauri 실구동과 NSIS 패키징:

```powershell
npm run desktop:dev
npm run desktop:build
```

macOS에서는 같은 명령이 플랫폼 설정에 따라 `.app`과 `.dmg`를 생성합니다. Apple Silicon·Intel 빌드, 설치 및 미검증 항목은 [macOS 안내](./docs/macos.md)에 정리했습니다. Windows의 기존 NSIS 릴리스와 자동 업데이트 경로는 유지합니다.

## Windows 공개 릴리스 및 업데이트

현재 Windows 설치 파일은 `Authenticode: NotSigned` 상태입니다. 따라서 Windows SmartScreen에서 게시자를 확인할 수 없다는 경고가 표시될 수 있습니다.

- 공개 릴리스: [SPECTRA 최신 릴리스](https://github.com/newskool4d-sketch/spectra-ai-usage-widget/releases/latest)
- v0.2.2부터 설치 파일 해시는 릴리스의 `SHA256SUMS.txt`에 제공합니다.
- 설치 전 릴리스 페이지의 SHA-256과 로컬 파일을 대조하세요.
- 공개용 Authenticode 인증서를 확보하면 서명된 설치 파일로 교체할 예정입니다.
- 공개 v0.2.1 사용자는 v0.2.2를 한 번 수동 설치해야 합니다. 이후에는 앱 창의 새 버전 안내에서 설치할 수 있습니다. [자동 업데이트 안내](./docs/release-updates.md)

데스크톱 앱은 430×720 미니 창으로 시작합니다. 닫기 버튼은 앱을 종료하지 않고 트레이로 숨기며, 트레이 왼쪽 클릭 또는 두 번째 앱 실행으로 미니 창을 다시 엽니다. 트레이 메뉴에서는 미니 창, 1280×860 대시보드, 숨기기, 종료를 선택할 수 있습니다. 패키징 결과는 `src-tauri/target/release/bundle/nsis/`에 생성됩니다. 대시보드 설정의 "메모리 절약 대기"를 켜면 닫을 때 WebView 창을 종료해 트레이만 남기고(기본 스트립 OFF 대기 시 약 31 MB, 스트립 ON 실측 33.6 MB), 다시 열 때 테마·창 모드·마지막 수치를 복원합니다(재표시 약 0.6초). 기본값은 숨기기입니다. 설정의 "작업표시줄 표시"를 켜면 주 작업표시줄 알림 영역 왼쪽에 Codex·Claude CI와 잔여율을 창 없이 표시하며, 표시가 켜진 동안 2분마다 Codex·Claude를 다시 확인하고 Claude Code가 로그인 토큰을 갱신하면 곧바로 반영합니다(기본값 꺼짐, 주 작업표시줄의 가로 배치만 지원).

작업표시줄의 Claude 잔여량은 `5h NN% · 7d NN%`로 5시간·주간 값을 함께 표시합니다. 각 값의 순서와 기간 라벨은 고정되며, 한쪽 데이터가 없으면 그 자리만 `—`로 표시합니다. Codex도 5시간 한도가 있는 요금제(ChatGPT Plus 등)이면 같은 방식으로 `5h NN% · 7d NN%`를 표시하고, 주간 한도만 있는 요금제는 값 하나를 표시합니다.

개인 정보가 제거된 네이티브 연결 진단:

```powershell
src-tauri\target\release\spectra-native.exe --provider-snapshot codex
src-tauri\target\release\spectra-native.exe --provider-snapshot claude
```

기준선 파일과 Figma 비의존성은 다음 명령으로 확인합니다.

```powershell
npm run verify:baseline
```

공용 디자인 토큰은 `styles/tokens.css`에 있으며, 토큰 구조는 다음 명령으로 확인합니다.

```powershell
npm run verify:tokens
```

브라우저 개발 서버는 `http://127.0.0.1:5173`을 사용합니다. 화면 폭에 따라 데스크톱 A 또는 모바일 C가 자동으로 선택됩니다.

기존 비교 기준선이 필요하면 `node server.mjs`로 별도 정적 서버를 실행한 뒤 다음 URL을 사용합니다.

- `?variant=A` — 한눈에 보기: 데스크톱용 요약 대시보드
- `?variant=B` — 서비스 비교: 서비스를 원형으로 놓고 한도를 비교하는 화면
- `?variant=C` — 모바일 알림: iOS 중심 알림 목록과 기기별 위젯

브라우저 제품 화면은 예시 snapshot을 사용합니다. 설치된 Tauri 앱은 공식 CLI에서 실제 한도 창을 받았을 때만 숫자를 표시합니다. 서비스 선택, 단위·기간 선택, 새로고침, 유리·불투명 모드가 실제로 작동합니다.

## 요금제 잔여량과 계정 연결

`src/data/providers.ts`의 `PlanQuota` 모델은 서비스마다 다른 요금제 한도를 다음 공통 필드로 표현합니다.

- `planName`, `accountLabel`: 요금제와 계정 표시명
- `windows`: 롤링·일일·주간·월간 등 한도 창, 사용률, 잔여률, 초기화 시각
- `connectionState`, `source`, `confidence`, `lastSyncedAt`: 연결 상태와 데이터 신뢰도
- `authMethod`: 공급자 공식 도구에 위임된 인증 경계

데스크톱 A에는 잔여량 요약·서비스별 잔여량·연결 카드가, 모바일 C에는 잔여량 히어로·계정 연결 카드·한도 알림이 들어갑니다.

Codex는 로그아웃 상태에서 `codex login`을 시작하고, 로그인 뒤 `codex app-server --stdio`의 `account/read`와 `account/rateLimits/read`를 호출합니다. App Server는 요청 때만 실행하며 응답 또는 제한 시간 뒤 종료합니다. API key 로그인은 ChatGPT 개인 요금제 한도로 취급하지 않습니다.

Claude는 Claude Code 자격 증명(Windows는 `~/.claude/.credentials.json`, macOS는 로그인 키체인의 `Claude Code-credentials` 항목)에 구독 로그인이 있으면 `claude auth status`를 실행하지 않고 공식 OAuth 사용량 endpoint에서 5시간·7일 한도를 바로 조회합니다. 같은 응답의 `limits`에 모델별 한도(예: `Fable` 주간 한도)가 있으면 별도 모델군으로 함께 읽어 미니창의 모델군 선택 상자와 대시보드에 표시하고, 작업표시줄·트레이 값은 계정 전체 한도만 씁니다. `claude auth status`는 로그인 정보를 읽지 못했거나 저장된 토큰이 만료됐거나 조회가 401·403으로 거부될 때만 15초 제한으로 실행하며, 만료된 토큰은 이 호출로 갱신한 뒤 같은 회차에 다시 조회합니다. 사용자가 `사용량 브리지 설치`를 선택하면 공식 status line 입력의 5시간·7일 `rate_limits` 필드만 정제해 저장합니다. 첫 Claude 응답 전에는 `첫 사용량 대기`로 표시될 수 있으며, 브리지 제거 시 기존 상태선 설정을 복원합니다.

공급자별 공식 인터페이스와 호환성 범위는 [`docs/integrations/provider-capability-matrix.md`](./docs/integrations/provider-capability-matrix.md), 데이터·자격 증명 경계는 [`docs/integrations/native-oauth.md`](./docs/integrations/native-oauth.md)에 기록합니다. 현재 활성 흐름은 별도 client ID나 SPECTRA 소유 token vault를 요구하지 않습니다. 공식 CLI가 자격 증명을 계속 관리합니다.

## Windows 로그인 시 작업표시줄에서 시작하기

이 소스로 빌드한 Windows 실행 파일에 `--taskbar-only` 인수 하나만 전달하면 미니 창과 WebView2를 만들지 않고 트레이에서 시작합니다. 로그인 예약의 실행 파일은 `spectra-native.exe`로, 인수는 `--taskbar-only`로 지정합니다. 사용 중인 구버전 실행 파일에는 이 옵션이 없을 수 있습니다.

설정에서 **작업표시줄 표시**를 켜 두면 본체가 즉시 사용량 조회를 시작합니다. 표시할 수치가 하나 이상 확보되면 작업표시줄에 나타납니다. 모든 조회가 실패하면 트레이 아이콘에서 창을 열어 연결을 확인할 수 있습니다.

같은 로그인 명령을 반복해도 이미 실행 중인 이 버전의 창을 열지 않습니다. 인수 없이 직접 실행하거나 트레이 아이콘을 누르면 미니 창을 열 수 있습니다. **메모리 절약 대기**를 켜 두면 창을 닫을 때 WebView2를 다시 해제합니다. 두 설정은 로그인 명령으로 변경되지 않습니다.

앱 업데이트는 미니 창이나 대시보드를 열 때 자동으로 확인합니다. 트레이에만 머무는 동안에는 새 버전 안내가 표시되지 않습니다.

## 메모리 정책

Antigravity 사용량 연결을 켜면 앱 시작과 수동 새로고침 때 로그인된 CLI의 `agy usage --json`을 실행합니다(1.5.22 이상). 작업표시줄 표시가 켜진 동안 Codex·Claude는 약 2분, Antigravity는 약 5분마다 확인합니다. Antigravity는 초기화 시각이 지나면 먼저 재조회하고, 20초 안에 응답이 없으면 유효한 이전 값만 표시합니다. 실패가 이어지면 재시도 간격을 최대 30분까지 늘립니다. 기존 상태줄 수집도 유지하며 둘 중 최신 수치를 사용합니다. 브리지를 제거하면 Antigravity 자동 조회도 중지됩니다. 자세한 기준은 [`docs/performance/memory-budget.md`](./docs/performance/memory-budget.md)에 있습니다.

## 디자인 방향

- 제품명: **SPECTRA**
- 글꼴: `Pretendard Variable` → `Pretendard` → `Noto Sans KR` → `Apple SD Gothic Neo` → `Malgun Gothic` 순서
- 재질: 내비게이션과 핵심 컨트롤에만 유리 효과를 쓰고, 내용 영역은 불투명도를 높여 읽기 편하게 구성
- 색상: 청록·파랑·보라·분홍·초록·겨자·테라코타를 낮은 채도로 사용
- 표현: 영문 대문자 라벨, 네온 후광, 과한 그라데이션을 줄이고 실제 운영 도구처럼 짧고 담백한 한국어를 사용
- 플랫폼: Apple의 반투명 재질과 Windows의 Mica/Acrylic 특성을 같은 디자인 토큰으로 조정

## 아직 다루지 않는 것

- OpenAI Codex·Claude의 비공개 웹 세션·스크래핑·잔여량 추정
- 조직 API 사용량과 ChatGPT/Claude 개인 구독 잔여량의 동일시
- 과거 사용량 분석·코드 서명
- 모든 AI 서비스가 공식 한도 API를 제공한다는 전제
- macOS Developer ID 서명·공증과 자동 업데이트
- iOS SwiftUI/WidgetKit 실구현

제품 런타임은 포커스 도크와 Claude·Codex·Antigravity 공급자를 포함합니다. 이전 시안 전환 UI는 기준선으로 별도 보관합니다.
