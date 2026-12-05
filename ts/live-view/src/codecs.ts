export interface Codec<S, P> {
  diff(before: S, after: S): P | undefined
  apply(value: S, patch: P): S | undefined
}

// View values use JSON data semantics. Property order carries no meaning.
function equal(a: unknown, b: unknown): boolean {
  if (a === b) return true
  if (!a || !b || typeof a !== "object" || typeof b !== "object" || Array.isArray(a) !== Array.isArray(b)) return false
  const x = a as Record<string, unknown>, y = b as Record<string, unknown>
  return Object.keys(x).length === Object.keys(y).length && Object.keys(x).every(k => Object.hasOwn(y,k) && equal(x[k],y[k]))
}
function changedRange<T>(a: readonly T[], b: readonly T[]) {
  let start = 0, end = a.length, nextEnd = b.length
  while (start < end && start < nextEnd && equal(a[start],b[start])) start++
  while (end > start && nextEnd > start && equal(a[end-1],b[nextEnd-1])) { end--; nextEnd-- }
  return { start, end, nextEnd }
}
function within(index: number, length: number) { return Number.isSafeInteger(index) && index >= 0 && index <= length }

export type Splice<T> = { index:number; deleteCount:number; insert:T[] }
export function orderedList<T>(idOf: (item:T)=>string | number): Codec<T[],Splice<T>[]> {
  return {
    diff(a,b) {
      const {start,end,nextEnd} = changedRange(a,b)
      if (start === end && start === nextEnd) return undefined
      return [{index:start,deleteCount:end-start,insert:b.slice(start,nextEnd)}]
    },
    apply(value,patch) {
      if (!Array.isArray(patch)) return undefined
      let copy = value.slice()
      for (const op of patch) {
        if (!op || !within(op.index,copy.length) || !within(op.deleteCount,copy.length-op.index) || !Array.isArray(op.insert)) return undefined
        copy = copy.slice(0,op.index).concat(op.insert,copy.slice(op.index+op.deleteCount))
      }
      return new Set(copy.map(idOf)).size === copy.length ? copy : undefined
    },
  }
}
export type TextSplice = { start:number; deleteCount:number; insert:string }
function boundary(s:string, i:number) {
  return !(i && i < s.length && /[\uD800-\uDBFF]/u.test(s[i-1]) && /[\uDC00-\uDFFF]/u.test(s[i]))
}
export const textSplice: Codec<string,TextSplice> = {
  diff(before,after) {
    if (before === after) return undefined
    const a = Array.from(before), b = Array.from(after)
    const {start,end,nextEnd} = changedRange(a,b)
    return {start:a.slice(0,start).join("").length, deleteCount:a.slice(start,end).join("").length, insert:b.slice(start,nextEnd).join("")}
  },
  apply(s,p) {
    if (!p || typeof p.insert !== "string" || !p.insert.isWellFormed() || !within(p.start,s.length) || !within(p.deleteCount,s.length-p.start)) return undefined
    const end = p.start+p.deleteCount
    return boundary(s,p.start) && boundary(s,end) ? s.slice(0,p.start)+p.insert+s.slice(end) : undefined
  },
}

export type TreeNode<T> = {id:string; value:T; children:TreeNode<T>[]}
export type TreeOp<T> =
  | {type:"insert"; id:string; parent:string|null; index:number; value:T}
  | {type:"remove"; id:string}
  | {type:"update"; id:string; value:T}
  | {type:"move"; id:string; parent:string|null; index:number}

function* walk<T>(nodes:TreeNode<T>[], parent:string|null=null): Generator<{list:TreeNode<T>[]; node:TreeNode<T>; index:number; parent:string|null}> {
  for (const [index,node] of nodes.entries()) {
    yield {list:nodes,node,index,parent}
    yield* walk(node.children,node.id)
  }
}
function locate<T>(tree:TreeNode<T>[],id:string) {
  for (const position of walk(tree)) if (position.node.id===id) return position
}
function edit<T>(tree:TreeNode<T>[], op:TreeOp<T>): boolean {
  if (!op || typeof op.id !== "string") return false
  const found = locate(tree,op.id)
  if (op.type === "remove") { if (!found) return false; found.list.splice(found.index,1); return true }
  if (op.type === "update") { if (!found || !Object.hasOwn(op,"value")) return false; found.node.value = op.value; return true }
  let node: TreeNode<T>
  if (op.type === "insert" && !found && Object.hasOwn(op,"value")) node = {id:op.id,value:op.value,children:[]}
  else if (op.type === "move" && found) [node] = found.list.splice(found.index,1)
  else return false
  const list = op.parent === null ? tree : locate(tree,op.parent)?.node.children
  if (!list || !within(op.index,list.length)) return false
  list.splice(op.index,0,node)
  return true
}
function copyTree<T>(tree:TreeNode<T>[]): TreeNode<T>[] {
  return tree.map(n=>({...n,children:copyTree(n.children)}))
}
export function treePatch<T>(): Codec<TreeNode<T>[],TreeOp<T>[]> {
  return {
    diff(before,after) {
      const work = copyTree(before), changes:TreeOp<T>[] = []
      const target = [...walk(after)]
      const parents = new Map(target.map(({node,parent}) => [node.id,parent]))
      if (parents.size !== target.length) return undefined
      for (const {parent,index:targetIndex,node:{id,value}} of target) {
        const list = parent === null ? work : locate(work,parent)?.node.children
        if (!list) return undefined
        // Translate final sibling order into the sequential patch's current index.
        let remaining = targetIndex
        let index = list.findIndex(child => parents.get(child.id) === parent && remaining-- === 0)
        if (index < 0) index = list.length
        const found = locate(work,id), ops:TreeOp<T>[] = []
        if (!found) ops.push({type:"insert",id,parent,index,value})
        else {
          if (!equal(found.node.value,value)) ops.push({type:"update",id,value})
          if (list[index]?.id !== id) ops.push({type:"move",id,parent,index})
        }
        for (const op of ops) { if (!edit(work,op)) return undefined; changes.push(op) }
      }
      for (const {node:{id}} of walk(before)) if (!parents.has(id) && locate(work,id)) {
        const op = {type:"remove" as const,id}; edit(work,op); changes.push(op)
      }
      return changes.length ? changes : undefined
    },
    apply(value,patch) {
      if (!Array.isArray(patch)) return undefined
      const ids = [...walk(value)].map(n=>n.node.id)
      if (new Set(ids).size !== ids.length) return undefined
      const copy = copyTree(value)
      return patch.every(op=>edit(copy,op)) ? copy : undefined
    },
  }
}
