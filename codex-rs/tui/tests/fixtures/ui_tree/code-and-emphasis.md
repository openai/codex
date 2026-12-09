# Input

```json
{
  "type": "text",
  "children": [
    "The main difference is ",
    {"type": "bold", "children": ["width"]},
    ". A ",
    {"type": "code", "children": ["205/65R15"]},
    " tire is ",
    {"type": "bold", "children": ["10 mm wider"]},
    " than a ",
    {"type": "code", "children": ["195/65R15"]},
    " tire."
  ]
}
```

# Render(54,3) @ 68d7d27fa9fae014dc270495760bd7c7673645f750957630ade749b7b34d21a6

```
The main difference is width. A 205/65R15 tire is 10
mm wider than a 195/65R15 tire.
```

## Styles

```
[
  {"at":[23,0],"text":"width","modifiers":["BOLD"]},
  {"at":[32,0],"text":"205/65R15","fg":"#63a8f8","bg":"#333333"},
  {"at":[50,0],"text":"10","modifiers":["BOLD"]},
  {"at":[0,1],"text":"mm wider","modifiers":["BOLD"]},
  {"at":[16,1],"text":"195/65R15","fg":"#63a8f8","bg":"#333333"}
]
```

# Render(35,4) narrow @ 070465e71c5afa7f27449763c46de5397e914756068445e5d84dd93a37571762

```
The main difference is width. A
205/65R15 tire is 10 mm wider than
a 195/65R15 tire.
```

## Styles

```
[
  {"at":[23,0],"text":"width","modifiers":["BOLD"]},
  {"at":[0,1],"text":"205/65R15","fg":"#63a8f8","bg":"#333333"},
  {"at":[18,1],"text":"10 mm wider","modifiers":["BOLD"]},
  {"at":[2,2],"text":"195/65R15","fg":"#63a8f8","bg":"#333333"}
]
```

# Render(30,4) narrower @ 8ea9dd59c6981b69b069041454a92fb988dc2ca4e91c9d9ee1e5be2dde631b7c

```
The main difference is width.
A 205/65R15 tire is 10 mm
wider than a 195/65R15 tire.
```

## Styles

```
[
  {"at":[23,0],"text":"width","modifiers":["BOLD"]},
  {"at":[2,1],"text":"205/65R15","fg":"#63a8f8","bg":"#333333"},
  {"at":[20,1],"text":"10 mm","modifiers":["BOLD"]},
  {"at":[0,2],"text":"wider","modifiers":["BOLD"]},
  {"at":[13,2],"text":"195/65R15","fg":"#63a8f8","bg":"#333333"}
]
```
