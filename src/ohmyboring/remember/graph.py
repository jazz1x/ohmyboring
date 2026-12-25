"""그래프 규칙 — 슬러그·canon·한자 (E3b).

포트 출처 — drudge/src/ingest.rs(슬러그·canon·한자).
순수 계산이라 그래프·DB 에 쓰는 일이 없다.
"""

from __future__ import annotations

#: said_by 가 낼 수 있는 화자 — SaidBy enum 이 Owner 하나뿐이라(frontmatter.rs:88-92)
#: 화자 노드도 이 하나다(store.rs:344 OWNER_SPEAKER_NODE).
OWNER_SPEAKER_NODE = "person:owner"


def has_han(text: str) -> bool:
    """한자(U+4E00..U+9FFF) 하나라도 있으면 참 — 모형이 중국어로 새어 나온 흔적을 걸러낸다
    (ingest.rs:319-321). 한글은 한자가 아니라 통과한다."""
    return any("\u4e00" <= ch <= "\u9fff" for ch in text)


def slugify(text: str) -> str:
    """소문자로 + 별칭(c++→cpp, c#→csharp, .net→dotnet) + [a-z0-9] 만 남긴다
    (ingest.rs:325-335). 구분자를 다 지워 철자 변형이 노드를 갈라놓는 일이 없게 한다."""
    normalized = text.lower().replace("c++", "cpp").replace("c#", "csharp").replace(".net", "dotnet")
    return "".join(ch for ch in normalized if ch.isascii() and ch.isalnum())


def canon(text: str) -> str:
    """claim 슬롯의 표기 정규화 — 소문자, 공백/_/- 뭉치를 하나의 - 로 접는다
    (ingest.rs:340-356). 「foo bar」와 「foo-bar」가 다른 슬롯이 되는 일이 없게 한다."""
    out: list[str] = []
    prev_sep = False
    for ch in text.lower():
        if ch.isspace() or ch in "_-":
            prev_sep = True
        else:
            if prev_sep and out:
                out.append("-")
            prev_sep = False
            out.append(ch)
    return "".join(out)


def group_key(text: str) -> str:
    """이름 맞추기 묶음의 키 — 점도 `-`·`_`·공백처럼 센 canon (ingest.rs group_key).
    묶음 짓기에만 쓴다. claim 슬롯(잠금 순서·봉인)은 그냥 canon 이다."""
    return canon(text.replace(".", "-"))
